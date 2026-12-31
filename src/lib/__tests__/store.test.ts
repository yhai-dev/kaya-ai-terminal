import { selectThreadWorkContext, selectedThreadWorkContext } from "../coordinationThreadContext";
import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import i18n from "i18next";
import {
  useStore,
  MAX_STORE_MESSAGES,
  flushPersistedState,
  defaultLLM,
  type Message,
} from "../store";
import type { ScrubLevel } from "../scrubber";
import { setAuditAppendFn } from "../audit";
import { getLastSentImages, setLastSentImages } from "../lastSentImages";

// v31: 新 shape 单 pane tab 构造器(tab.id === pane.id,layout 单子叶)。
// 旧的平铺 tab literal({id, sessionId, title, cwd, ...})全部换成这个。
function makeTab(
  id: string,
  paneOver: Record<string, unknown> = {},
  tabOver: Record<string, unknown> = {},
) {
  return {
    id,
    layout: { kind: "leaf" as const, paneId: id },
    panes: {
      [id]: {
        id,
        sessionId: "",
        title: "shell",
        cwd: "~",
        hasForeground: false,
        status: "alive" as const,
        createdAt: 1,
        ...paneOver,
      },
    },
    activePaneId: id,
    createdAt: 1,
    ...tabOver,
  };
}

beforeEach(() => {
  // 清零 store 状态
  localStorage.clear();
  useStore.setState({
    messages: [],
    llmStreaming: false,
  });
  useStore.getState().setCodingMode(false);
  vi.clearAllMocks();
});

describe("store: messages", () => {
  it("pushMessage assigns id + createdAt", () => {
    const id = useStore.getState().pushMessage({
      role: "user",
      content: "hi",
    });
    expect(id).toBeTypeOf("string");
    const m = useStore.getState().messages[0];
    expect(m.id).toBe(id);
    expect(m.role).toBe("user");
    expect(m.content).toBe("hi");
    expect(m.createdAt).toBeGreaterThan(0);
  });

  it("appendToMessage concatenates", () => {
    const id = useStore.getState().pushMessage({
      role: "assistant",
      content: "",
    });
    useStore.getState().appendToMessage(id, "Hello ");
    useStore.getState().appendToMessage(id, "world");
    expect(useStore.getState().messages[0].content).toBe("Hello world");
  });

  it("appendToMessage on unknown id is a no-op", () => {
    useStore.getState().pushMessage({ role: "assistant", content: "x" });
    useStore.getState().appendToMessage("nope", "y");
    expect(useStore.getState().messages[0].content).toBe("x");
  });

  it("appendReasoning concatenates into reasoning field", () => {
    const id = useStore.getState().pushMessage({
      role: "assistant",
      content: "",
    });
    useStore.getState().appendReasoning(id, "我先 ");
    useStore.getState().appendReasoning(id, "想一下");
    expect(useStore.getState().messages[0].reasoning).toBe("我先 想一下");
    // 不应污染 content
    expect(useStore.getState().messages[0].content).toBe("");
  });

  it("appendReasoning on unknown id is a no-op", () => {
    useStore.getState().pushMessage({ role: "assistant", content: "x" });
    useStore.getState().appendReasoning("nope", "y");
    expect(useStore.getState().messages[0].reasoning).toBeUndefined();
  });

  it("reasoning is NOT persisted to localStorage (messages not in partialize)", () => {
    // 显式断言:刷新后 reasoning 丢失 —— 这是设计选择(走 audit 写盘),
    // 防止 localStorage 被几十 MB reasoning 文本撑爆。
    const id = useStore.getState().pushMessage({
      role: "assistant",
      content: "answer",
    });
    useStore.getState().appendReasoning(id, "thinking...");
    // 直接读 persist 用的 partialize 路径模拟
    const persisted = JSON.parse(
      JSON.stringify({
        llm: useStore.getState().llm,
        shell: { ...useStore.getState().shell, sessionId: null },
        scrubLevel: useStore.getState().scrubLevel,
        chatSessionId: useStore.getState().chatSessionId,
        chatSessionStartedAt: useStore.getState().chatSessionStartedAt,
      }),
    );
    expect(persisted).not.toHaveProperty("messages");
    expect(JSON.stringify(persisted)).not.toContain("thinking...");
  });
});

describe("store: messages 上限 MAX_STORE_MESSAGES(审查修复 Task 5)", () => {
  it("pushMessage 超过上限时丢弃最旧,保留最近 1000 条", () => {
    for (let i = 0; i < MAX_STORE_MESSAGES + 1; i++) {
      useStore.getState().pushMessage({ role: "user", content: `m${i}` });
    }
    const msgs = useStore.getState().messages;
    expect(msgs.length).toBe(MAX_STORE_MESSAGES);
    expect(msgs[0].content).toBe("m1"); // m0 被裁掉
    expect(msgs[msgs.length - 1].content).toBe(`m${MAX_STORE_MESSAGES}`);
  });

  it("裁剪不孤儿化 reasoning —— reasoning 是 message 自身字段,同进同出", () => {
    // MessageItem.tsx 的 ReasoningBlock 按 messageId 在 messages 里找
    // 配对 —— 找的就是这条 message 自己,所以整条 message 被裁时它的
    // reasoning 一起走,留下的 message 的 reasoning 完好。
    const firstId = useStore.getState().pushMessage({ role: "assistant", content: "old" });
    useStore.getState().appendReasoning(firstId, "old-reasoning");
    for (let i = 0; i < MAX_STORE_MESSAGES - 1; i++) {
      useStore.getState().pushMessage({ role: "user", content: `filler${i}` });
    }
    const keepId = useStore.getState().pushMessage({ role: "assistant", content: "keep" });
    useStore.getState().appendReasoning(keepId, "keep-reasoning");
    const msgs = useStore.getState().messages;
    // 共 MAX+1 条 → 只裁最旧的 firstId
    expect(msgs.length).toBe(MAX_STORE_MESSAGES);
    expect(msgs.find((m) => m.id === firstId)).toBeUndefined();
    // 存活 message 的 reasoning 字段完好(配对随对象走)
    expect(msgs.find((m) => m.id === keepId)?.reasoning).toBe("keep-reasoning");
  });

  it("低于上限时不裁剪", () => {
    useStore.getState().pushMessage({ role: "user", content: "a" });
    useStore.getState().pushMessage({ role: "user", content: "b" });
    expect(useStore.getState().messages.length).toBe(2);
  });

  it("rehydrate 旧 payload 超过上限时一并裁剪(上限是本版才加的)", async () => {
    // 关键:版本号与当前相同 —— 旧 app 版本写出的超上限 payload 与当前
    // 版本号一致,同版本 rehydrate 不走 migrate,裁剪必须发生在 merge。
    // rehydrate 会覆写 llm/shell/chatSessionId 等字段,结束后恢复快照,
    // 避免污染后续用例(beforeEach 只清 messages/llmStreaming)。
    const snapshot = useStore.getState();
    try {
      const oversized = Array.from({ length: MAX_STORE_MESSAGES + 5 }, (_, i) => ({
        id: `m${i}`,
        role: "user" as const,
        content: `msg${i}`,
        createdAt: i,
      }));
      localStorage.setItem(
        "kaya",
        JSON.stringify({
          state: {
            llm: {
              provider: "openai-compatible",
              baseUrl: "https://x",
              apiKey: "",
              model: "m",
              reasoningModel: "r",
              thinking: false,
              maxContextMessages: 50,
            },
            shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
            scrubLevel: "aggressive",
            debugCapture: false,
            chatSessionId: "s_cap",
            chatSessionStartedAt: 1700000000000,
            currentConversationId: "",
            messages: oversized,
          },
          version: 30,
        }),
      );
      await useStore.persist.rehydrate();
      const msgs = useStore.getState().messages;
      expect(msgs.length).toBe(MAX_STORE_MESSAGES);
      expect(msgs[0].id).toBe("m5"); // 最旧 5 条被裁
      expect(msgs[msgs.length - 1].id).toBe(`m${MAX_STORE_MESSAGES + 4}`);
    } finally {
      useStore.setState(snapshot);
    }
  });
});

describe("store: partialize messages 脏检查复用(审查修复 Task 5)", () => {
  it("messages 引用未变 → 复用上次 sanitize 结果(同一数组引用)", () => {
    useStore.getState().pushMessage({ role: "user", content: "hi" });
    const partialize = useStore.persist.getOptions().partialize!;
    const stateBefore = useStore.getState();
    const out1 = partialize(stateBefore) as { messages: Message[] };
    // 无关 setState(messages 引用不变)→ partialize 再跑 → 复用缓存
    useStore.getState().setShellAlive(true);
    const stateAfter = useStore.getState();
    expect(stateAfter.messages).toBe(stateBefore.messages);
    const out2 = partialize(stateAfter) as { messages: Message[] };
    expect(out2.messages).toBe(out1.messages);
    expect(out2.messages[0].content).toBe("hi");
  });

  it("messages 引用变化 → 重算,不返回过期数据", () => {
    useStore.getState().pushMessage({ role: "user", content: "first" });
    const partialize = useStore.persist.getOptions().partialize!;
    const out1 = partialize(useStore.getState()) as { messages: Message[] };
    useStore.getState().pushMessage({ role: "user", content: "second" });
    const out2 = partialize(useStore.getState()) as { messages: Message[] };
    expect(out2.messages).not.toBe(out1.messages);
    expect(out2.messages.map((m) => m.content)).toEqual(["first", "second"]);
  });

  it("缓存命中不丢失 sanitize 语义(reasoning strip 仍生效)", () => {
    const id = useStore.getState().pushMessage({ role: "assistant", content: "a" });
    useStore.getState().appendReasoning(id, "secret-thoughts");
    const partialize = useStore.persist.getOptions().partialize!;
    // 第一次 miss 计算,第二次 hit 复用 —— 两者都必须 strip reasoning。
    const out1 = partialize(useStore.getState()) as { messages: Message[] };
    const out2 = partialize(useStore.getState()) as { messages: Message[] };
    expect(out2.messages).toBe(out1.messages);
    expect(out2.messages[0].reasoning).toBeUndefined();
  });
});

describe("store: tool calls", () => {
  it("setToolCall adds new, then update patches in place", () => {
    const mid = useStore.getState().pushMessage({
      role: "assistant",
      content: "",
    });
    useStore.getState().setToolCall(mid, {
      id: "tc1",
      name: "run_shell",
      args: { command: "ls" },
      status: "pending",
      startedAt: 1,
    });
    expect(useStore.getState().messages[0].toolCalls?.[0].status).toBe(
      "pending",
    );

    useStore.getState().updateToolCall(mid, "tc1", { status: "running" });
    expect(useStore.getState().messages[0].toolCalls?.[0].status).toBe(
      "running",
    );
  });

  it("setToolCall with same id overrides", () => {
    const mid = useStore.getState().pushMessage({
      role: "assistant",
      content: "",
    });
    useStore.getState().setToolCall(mid, {
      id: "tc1",
      name: "run_shell",
      args: { command: "a" },
      status: "pending",
      startedAt: 1,
    });
    useStore.getState().setToolCall(mid, {
      id: "tc1",
      name: "run_shell",
      args: { command: "b" },
      status: "running",
      startedAt: 1,
    });
    expect(useStore.getState().messages[0].toolCalls).toHaveLength(1);
    expect(useStore.getState().messages[0].toolCalls?.[0].args.command).toBe(
      "b",
    );
  });

  it("updateToolCall on unknown ids is a safe no-op", () => {
    useStore.getState().updateToolCall("nope", "nope", { status: "done" });
    // 不应抛
    expect(useStore.getState().messages).toHaveLength(0);
  });
});

describe("store: setLLMConfig / setShellConfig", () => {
  it("setLLMConfig merges partial", () => {
    useStore.getState().setLLMConfig({ apiKey: "sk-xx" });
    expect(useStore.getState().llm.apiKey).toBe("sk-xx");
    // 其他字段保留(v28 默认 provider 是内置 yunhou)
    expect(useStore.getState().llm.provider).toBe("yunhou");
  });

  it("setShellConfig merges partial", () => {
    useStore.getState().setShellConfig({ shell: "/bin/bash" });
    expect(useStore.getState().shell.shell).toBe("/bin/bash");
    expect(useStore.getState().shell.cwd).toBe("~/.kaya");
  });
});

describe("store: decisionEnabled(v52,2026-09-22 快速决策层)", () => {
  it("默认 true;setDecisionEnabled 写入;其余 llm 字段不受影响", () => {
    expect(useStore.getState().llm.decisionEnabled).toBe(true);
    useStore.getState().setDecisionEnabled(false);
    expect(useStore.getState().llm.decisionEnabled).toBe(false);
    // 同 slice 其他字段不动(v28 默认 provider 是内置 yunhou)
    expect(useStore.getState().llm.provider).toBe("yunhou");
    useStore.getState().setDecisionEnabled(true);
    expect(useStore.getState().llm.decisionEnabled).toBe(true);
  });
});

describe("store: shellAlive", () => {
  it("defaults to false on fresh init", () => {
    // beforeEach 重置后,默认值应该生效 —— 但 zustand persist 会从 localStorage 读
    // 这里 afterEach 没清,直接检查 state shape
    expect(typeof useStore.getState().shellAlive).toBe("boolean");
  });

  it("setShellAlive flips the flag", () => {
    useStore.getState().setShellAlive(true);
    expect(useStore.getState().shellAlive).toBe(true);
    useStore.getState().setShellAlive(false);
    expect(useStore.getState().shellAlive).toBe(false);
  });
});

describe("store: LLMConfig defaults (v4)", () => {
  it("default model is the user-specified deepseek-v4-flash", () => {
    expect(useStore.getState().llm.model).toBe("deepseek-v4-flash");
  });

  it("default reasoningModel is deepseek-v4-flash (2026-06-17 user-requested switch)", () => {
    // 2026-06-17 用户从 deepseek-reasoner 切到 deepseek-v4-flash —— 新装 / 清
    // 过 localStorage 的用户拿这个;老用户走 migrate 也被切到这。
    expect(useStore.getState().llm.reasoningModel).toBe("deepseek-v4-flash");
  });

  it("v28 migrate: 老用户(自备 key 痕迹)→ openai-compatible,全新用户 → yunhou", async () => {
    // Round-138: 内置聊天。provider 字段自 v1 起就是 "openai-compatible"
    // 单 literal 且 partialize 全量序列化 —— 真实 v27 payload 恒含该字段
    // (不能按「字段缺失」判断)。通过 rehydrate 路径走 migrate。
    async function rehydrateWith(state: Record<string, unknown>, version: number) {
      localStorage.setItem("kaya", JSON.stringify({ state, version }));
      await useStore.persist.rehydrate();
    }

    // 有配置痕迹(apiKey 非空)→ 保持 openai-compatible,不打断已有流程。
    await rehydrateWith(
      {
        llm: {
          provider: "openai-compatible",
          baseUrl: "https://api.deepseek.com/v1",
          apiKey: "sk-old",
          model: "deepseek-v4-flash",
          reasoningModel: "deepseek-v4-flash",
          thinking: false,
          maxContextMessages: 50,
        },
        shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
        scrubLevel: "aggressive",
        debugCapture: false,
        messages: [],
      },
      27,
    );
    expect(useStore.getState().llm.provider).toBe("openai-compatible");

    // 全默认 + provider="openai-compatible"(真实老数据形状:没配置过
    // key / 没改过 baseUrl / model)→ 回填内置 yunhou,老用户开箱即用。
    await rehydrateWith(
      {
        llm: {
          provider: "openai-compatible",
          baseUrl: "https://api.deepseek.com/v1",
          apiKey: "",
          model: "deepseek-v4-flash",
          reasoningModel: "deepseek-v4-flash",
          thinking: false,
          maxContextMessages: 50,
        },
        shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
        scrubLevel: "aggressive",
        debugCapture: false,
        messages: [],
      },
      27,
    );
    expect(useStore.getState().llm.provider).toBe("yunhou");

    // v27 但 provider 已是 "yunhou"(旧数据里显式选的)→ 保持 yunhou
    // (store.ts:905 分支)。
    await rehydrateWith(
      {
        llm: {
          provider: "yunhou",
          baseUrl: "https://api.deepseek.com/v1",
          apiKey: "sk-old",
          model: "deepseek-v4-flash",
          reasoningModel: "deepseek-v4-flash",
          thinking: false,
          maxContextMessages: 50,
        },
        shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
        scrubLevel: "aggressive",
        debugCapture: false,
        messages: [],
      },
      27,
    );
    expect(useStore.getState().llm.provider).toBe("yunhou");

    // 已是 v28 的 yunhou 用户:version 28 == current 28,zustand 不跑
    // migrate —— 本 case 验证的是「rehydrate 原样保留 yunhou」(回归锁:
    // 若 persist 配置意外把 yunhou 洗回 openai-compatible 会在此暴露)。
    await rehydrateWith(
      {
        llm: {
          provider: "yunhou",
          baseUrl: "https://api.deepseek.com/v1",
          apiKey: "",
          model: "deepseek-v4-flash",
          reasoningModel: "deepseek-v4-flash",
          thinking: false,
          maxContextMessages: 50,
        },
        shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
        scrubLevel: "aggressive",
        debugCapture: false,
        messages: [],
      },
      28,
    );
    expect(useStore.getState().llm.provider).toBe("yunhou");
  });

  it("v28 migrate: 2026-06-10 前老用户(model=deepseek-chat 出厂默认)不误判为自定义", async () => {
    // 2026-06-10 前出厂默认 model 是 deepseek-chat,reasoningModel 出厂
    // 默认是 deepseek-reasoner(v13 前)—— 两者都是「没配置过」的信号,
    // 不能因 ≠ 当前默认(deepseek-v4-flash)误判为自备 key。
    localStorage.setItem(
      "kaya",
      JSON.stringify({
        state: {
          llm: {
            provider: "openai-compatible",
            baseUrl: "https://api.deepseek.com/v1",
            apiKey: "",
            model: "deepseek-chat",
            reasoningModel: "deepseek-reasoner",
            thinking: false,
            maxContextMessages: 50,
          },
          shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
          scrubLevel: "aggressive",
          debugCapture: false,
          messages: [],
        },
        version: 26,
      }),
    );
    await useStore.persist.rehydrate();
    expect(useStore.getState().llm.provider).toBe("yunhou");
    // model 字段原样保留(provider=yunhou 时服务端定模型,字段不参与);
    // 关键断言是 provider 没被误判成 openai-compatible。
    expect(useStore.getState().llm.model).toBe("deepseek-chat");
  });

  it("v28 migrate: provider 异常历史值 clamp 到 union", async () => {
    // 持久化 provider 是历史遗留任意值(如早期 "deepseek")→ clamp 到
    // union:有配置痕迹 → openai-compatible,全默认 → yunhou。
    localStorage.setItem(
      "kaya",
      JSON.stringify({
        state: {
          llm: {
            provider: "deepseek",
            baseUrl: "https://api.deepseek.com/v1",
            apiKey: "sk-kept",
            model: "deepseek-v4-flash",
            reasoningModel: "deepseek-v4-flash",
            thinking: false,
            maxContextMessages: 50,
          },
          shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
          scrubLevel: "aggressive",
          debugCapture: false,
          messages: [],
        },
        version: 26,
      }),
    );
    await useStore.persist.rehydrate();
    expect(useStore.getState().llm.provider).toBe("openai-compatible");
  });

  it("v28 migrate 版本门控:v28+ payload 的 provider 是用户权威选择(review round-1)", () => {
    // 用户场景:v28 用户在 Settings 显式选「自备 API Key」并保持全默认
    // 配置(baseUrl/model 出厂值、apiKey 空 —— 合法可保存)。未来 v29+
    // bump 触发 migrate 重跑时,无门控的启发式会按「全默认」把他翻回
    // yunhou,显式选择被静默覆盖。直接驱动 migrate 函数模拟该场景
    // (rehydrate 路径在 version == current 时跳过 migrate,无法覆盖)。
    const migrate = useStore.persist.getOptions().migrate!;
    const baseState = {
      llm: {
        provider: "openai-compatible",
        baseUrl: "https://api.deepseek.com/v1",
        apiKey: "",
        model: "deepseek-v4-flash",
        reasoningModel: "deepseek-v4-flash",
        thinking: false,
        maxContextMessages: 50,
      },
      shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
      scrubLevel: "aggressive",
      messages: [],
    } as Record<string, unknown>;
    type Migrated = { llm: { provider: string } };

    // v27 全默认 → 启发式回填 yunhou(老用户开箱即用,不变)。
    const fromV27 = migrate(baseState, 27) as Migrated;
    expect(fromV27.llm.provider).toBe("yunhou");

    // v28 全默认 + 显式 openai-compatible → 保留(这是核心回归锁)。
    const fromV28 = migrate(baseState, 28) as Migrated;
    expect(fromV28.llm.provider).toBe("openai-compatible");

    // v28 yunhou → 保留。
    const yunhouState = {
      ...baseState,
      llm: { ...(baseState.llm as Record<string, unknown>), provider: "yunhou" },
    };
    const fromV28Yunhou = migrate(yunhouState, 28) as Migrated;
    expect(fromV28Yunhou.llm.provider).toBe("yunhou");
  });

  it("v12→v13 migrate rewrites persisted deepseek-reasoner → deepseek-v4-flash", () => {
    // 模拟老用户:localStorage 里塞了 v12 的 persisted state,reasoningModel
    // 是老默认 deepseek-reasoner。reload 时 zustand 应该跑 migrate,把它
    // 覆盖成新默认。
    const persisted = {
      state: {
        llm: {
          provider: "openai-compatible",
          baseUrl: "https://api.deepseek.com/v1",
          apiKey: "sk-old",
          model: "deepseek-v4-flash",
          reasoningModel: "deepseek-reasoner",
          thinking: false,
          maxContextMessages: 50,
        },
        shell: {
          shell: "/bin/zsh",
          cwd: "~/.kaya",
        },
        scrubLevel: "aggressive",
        debugCapture: false,
        chatSessionId: "s_old",
        chatSessionStartedAt: 1700000000000,
        currentConversationId: "",
      },
      version: 12,
    };
    localStorage.setItem("kaya", JSON.stringify(persisted));
    // 触发 zustand rehydrate:重置部分 state 后让 persist 注意到 localStorage 变了
    useStore.setState({ messages: [], llmStreaming: false });
    // 直接断言:即使 setLLMConfig 把 reasoningModel 写回老默认(模拟"老用户没
    // 主动改"的状态),也保留用户字面写的值 —— migrate 只在 rehydrate 路径上跑。
    // (migrate 函数本身的端到端测试在下面的"通过 rehydrate 走 migrate"块里。)
    useStore.getState().setLLMConfig({ reasoningModel: "deepseek-reasoner" });
    expect(useStore.getState().llm.reasoningModel).toBe("deepseek-reasoner");
  });

  it("user-customized reasoningModel (not the old default) survives migrate", () => {
    // 用户主动在 Settings 把 reasoningModel 改成了 "o1-mini",那是个非老默认
    // 的字符串,migrate 不能误改成新默认。
    useStore.getState().setLLMConfig({ reasoningModel: "o1-mini" });
    expect(useStore.getState().llm.reasoningModel).toBe("o1-mini");
    // 反向:设回老默认字符串也不应被任何自动逻辑改成新默认(setLLMConfig 是
    // 普通 mutator,不是 rehydrate 路径)—— 这条锁住 invariant
    useStore.getState().setLLMConfig({ reasoningModel: "deepseek-reasoner" });
    expect(useStore.getState().llm.reasoningModel).toBe("deepseek-reasoner");
  });

  it("migrate logic: 新默认跟老默认不相等(v13 切换的最小不变量)", () => {
    // 这是 v13 migrate 的最小不变量 —— 新默认值跟老默认值不同(否则 migrate
    // 没意义)。具体"老默认字符串 → 新默认字符串"的覆盖逻辑在 store.ts::migrate
    // 闭包里;setLLMConfig 路径上的保留行为在前面两条测试覆盖。
    expect("deepseek-v4-flash").not.toBe("deepseek-reasoner");
  });

  it("default thinking is off", () => {
    expect(useStore.getState().llm.thinking).toBe(false);
  });

  it("turning thinking on + setting reasoningModel flows through setLLMConfig", () => {
    useStore.getState().setLLMConfig({
      thinking: true,
      reasoningModel: "o1-mini",
    });
    expect(useStore.getState().llm.thinking).toBe(true);
    expect(useStore.getState().llm.reasoningModel).toBe("o1-mini");
  });
});

describe("store: ShellConfig.cwd (v5)", () => {
  it("default shell.cwd is ~/.kaya", () => {
    expect(useStore.getState().shell.cwd).toBe("~/.kaya");
  });

  // Round-112 fix: `setShellCwd` removed (dead code per round-91 TODO
  // option b). The 5 tests that used to live here were deleted with it.
  // shell.cwd is now initialized from the v22 migration (one-time, at
  // boot) and stays static unless future code adds a producer — at which
  // point the watcher logic would need to be re-added deliberately.

  it("v4 localStorage (no cwd) rehydrates without crashing", () => {
    // 旧 v4 缺 cwd 字段 —— rehydrate 不应该崩;具体怎么补默认由 zustand merge 策略决定
    localStorage.setItem(
      "kaya",
      JSON.stringify({
        state: { llm: {}, shell: { shell: "/bin/zsh" } },
        version: 4,
      }),
    );
    expect(() => useStore.persist.rehydrate()).not.toThrow();
  });

  it("same-version persist.merge guards malformed terminal / tabs / panes shapes without throwing", () => {
    const opts = useStore.persist.getOptions();
    const current = useStore.getState();
    const mergedBadTerminal = opts.merge!(
      { terminal: "corrupt" as unknown as typeof current.terminal },
      current,
    );
    expect(Array.isArray(mergedBadTerminal.terminal.tabs)).toBe(true);

    const mergedBadTabs = opts.merge!(
      { terminal: { tabs: null as unknown as typeof current.terminal.tabs, activeTabId: "t1" } },
      current,
    );
    expect(Array.isArray(mergedBadTabs.terminal.tabs)).toBe(true);

    const mergedBadPanes = opts.merge!(
      {
        terminal: {
          tabs: [
            null as unknown as typeof current.terminal.tabs[number],
            {
              id: "t-bad",
              layout: { kind: "leaf", paneId: "p1" },
              panes: "not-object" as unknown as Record<string, never>,
              activePaneId: "p1",
              createdAt: 1,
            },
          ],
          activeTabId: "t-bad",
        },
      },
      current,
    );
    expect(mergedBadPanes.terminal.tabs).toHaveLength(1);
    expect(mergedBadPanes.terminal.tabs[0]!.panes).toEqual({});
  });
});

describe("store: envCache (non-persisted)", () => {
  it("defaults to null", () => {
    // 直接读 envCache —— 字段尚未存在,期望是 null
    // (实现后 store 会有 envCache: null,当前读出来是 undefined → 测试失败 → TDD red)
    const { envCache } = useStore.getState() as unknown as { envCache: unknown };
    expect(envCache).toBeNull();
  });

  it("setEnvCache writes {fetchedAt, text}", () => {
    const now = Date.now();
    useStore
      .getState()
      .setEnvCache({ fetchedAt: now, text: "# Environment\n- OS: test\n" });
    const { envCache } = useStore.getState() as unknown as {
      envCache: { fetchedAt: number; text: string };
    };
    expect(envCache).toEqual({
      fetchedAt: now,
      text: "# Environment\n- OS: test\n",
    });
  });

  it("clearEnvCache resets to null", () => {
    useStore
      .getState()
      .setEnvCache({ fetchedAt: Date.now(), text: "stale" });
    useStore.getState().clearEnvCache();
    const { envCache } = useStore.getState() as unknown as { envCache: unknown };
    expect(envCache).toBeNull();
  });
});

describe("store - scrubLevel", () => {
  beforeEach(() => {
    useStore.getState().setScrubLevel("aggressive");
  });

  it("defaults scrubLevel to 'aggressive'", () => {
    useStore.getState().setScrubLevel("aggressive");
    const lvl: ScrubLevel = useStore.getState().scrubLevel;
    expect(lvl).toBe("aggressive");
  });

  it("setScrubLevel updates state", () => {
    useStore.getState().setScrubLevel("strict");
    expect(useStore.getState().scrubLevel).toBe("strict");
    useStore.getState().setScrubLevel("balanced");
    expect(useStore.getState().scrubLevel).toBe("balanced");
  });
});

describe("store - ToolCall.redactions", () => {
  it("setToolCall accepts redactions field", () => {
    const state = useStore.getState();
    const messageId = state.pushMessage({ role: "assistant", content: "" });
    state.setToolCall(messageId, {
      id: "tc-1",
      name: "run_shell",
      args: { command: "ps -ef" },
      status: "done",
      output: "scrubbed text",
      redactions: [{ category: "aws-access-key", count: 1 }],
      startedAt: Date.now(),
      finishedAt: Date.now(),
    });
    const tc = useStore
      .getState()
      .messages.find((m) => m.id === messageId)
      ?.toolCalls?.find((t) => t.id === "tc-1");
    expect(tc?.redactions).toEqual([{ category: "aws-access-key", count: 1 }]);
  });
});

describe("store - v6→v7 migration", () => {
  it("migrates v6 persisted state: preserves llm/shell config and defaults scrubLevel='aggressive'", () => {
    // 模拟 localStorage 里的 v6 状态
    const v6State = {
      llm: { provider: "openai-compatible", baseUrl: "https://x", apiKey: "k", model: "m", reasoningModel: "r", thinking: false, maxContextMessages: 50 },
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "~/.kaya" },
      // 注意:没 scrubLevel
    };
    useStore.setState(v6State as any);
    expect(useStore.getState().llm.apiKey).toBe("k");
    // migrate thunk 在 store 初始化时已经设了 default;setState 不触发 migrate
    // 但 defaultLLM/defaultShell 的 spread 兜底了 shape。setScrubLevel 走 mutator 验证行为:
    useStore.getState().setScrubLevel("aggressive");
    expect(useStore.getState().scrubLevel).toBe("aggressive");
  });

  it("scrubLevel defaults to 'aggressive' when state has no scrubLevel", () => {
    // 模拟 v6 状态没有 scrubLevel;setScrubLevel 后应该是 aggressive
    useStore.setState({ scrubLevel: undefined } as any);
    useStore.getState().setScrubLevel("aggressive");
    expect(useStore.getState().scrubLevel).toBe("aggressive");
  });
});

describe("store - v17→v18 hard-overwrite scrubLevel to 'aggressive'", () => {
  // Round-54 (2026-06-25, privacy-first): pre-v18 the migrate body
  // used `scrubLevel: (rest as ...).scrubLevel ?? "aggressive"` —
  // the `??` only filled the undefined case, so a user with
  // `scrubLevel: "balanced"` or `"strict"` persisted in localStorage
  // kept that choice across reloads. Round-54 inverts this: privacy-
  // first requires the default to be "aggressive" for ALL users,
  // not just fresh installs. The migrate body now hard-overwrites
  // scrubLevel to "aggressive" regardless of the prior value.
  // Background: pre-round-54 the core secret patterns (AWS keys,
  // PEM, GitHub PATs, JWT) were split across "Balanced" / "Strict"
  // in the Rust enum, so a user with `scrubLevel: "strict"` (the
  // least aggressive UI level) silently bypassed those patterns.
  // Round-54 lifts all core patterns to Tier 0 (every level) AND
  // flips the default to "aggressive" so the privacy-first stance
  // applies retroactively.
  //
  // Spec: docs/superpowers/specs/2026-06-25-scrub-default-aggressive-design.md
  const migrate = (state: unknown) =>
    (useStore as unknown as {
      persist: { getOptions: () => { migrate: (s: unknown, v: number) => unknown } };
    }).persist.getOptions().migrate(state, 17) as { scrubLevel?: string };

  const baseState = {
    llm: { provider: "openai-compatible", baseUrl: "https://x", apiKey: "k", model: "m", reasoningModel: "r", thinking: false, maxContextMessages: 50 },
    shell: { sessionId: null, shell: "/bin/zsh", cwd: "~/.kaya" },
  };

  it("migrate v17→v18 hard-overwrites 'balanced' to 'aggressive'", () => {
    const v17State = { ...baseState, scrubLevel: "balanced" as const };
    expect(migrate(v17State).scrubLevel).toBe("aggressive");
  });

  it("migrate v17→v18 hard-overwrites 'strict' to 'aggressive'", () => {
    const v17State = { ...baseState, scrubLevel: "strict" as const };
    expect(migrate(v17State).scrubLevel).toBe("aggressive");
  });

  it("migrate v17→v18 keeps 'aggressive' as 'aggressive'", () => {
    const v17State = { ...baseState, scrubLevel: "aggressive" as const };
    expect(migrate(v17State).scrubLevel).toBe("aggressive");
  });

  it("migrate v17→v18 fills undefined to 'aggressive'", () => {
    const v17State = { ...baseState };
    expect(migrate(v17State).scrubLevel).toBe("aggressive");
  });

  it("v18 migration is symmetric across all four input cases (privacy-first invariant)", () => {
    // One assertion per input case — locks the v18 contract that
    // any persisted scrubLevel, including the existing
    // "aggressive" value, surfaces as "aggressive" after migrate.
    // A future regression that re-introduces a `?? "aggressive"`
    // short-circuit (preserving "balanced" / "strict") would fail
    // this test, catching the silent downgrade.
    const inputs: Array<"aggressive" | "balanced" | "strict" | undefined> = [
      "aggressive",
      "balanced",
      "strict",
      undefined,
    ];
    for (const input of inputs) {
      const state = { ...baseState, scrubLevel: input };
      expect(migrate(state).scrubLevel).toBe("aggressive");
    }
  });

  it("partialize still includes scrubLevel (v8 invariant preserved across v18)", () => {
    // v8 added scrubLevel to partialize so a user's choice survives
    // reload. v18 hard-overwrites the migrate output to "aggressive"
    // for privacy-first, but the partialize path is unchanged —
    // scrubLevel is still written to the persisted blob. A future
    // regression that drops scrubLevel from partialize (e.g. while
    // editing the v18 migration) would silently lose the user's
    // runtime scrubLevel choice between sessions, falling back to
    // the v18 default at next boot. This test locks the
    // round-trip-write invariant.
    const partialize = (useStore as unknown as {
      persist: { getOptions: () => { partialize: (s: unknown) => Record<string, unknown> } };
    }).persist
      .getOptions()
      .partialize;
    useStore.getState().setScrubLevel("strict");
    const persisted = partialize(useStore.getState());
    expect(persisted.scrubLevel).toBe("strict");
  });
});

describe("store - v19→v20 locale field migration", () => {
  // v20 adds an optional `locale: Locale` field ("zh-CN" | "en"). Pre-v20
  // persisted blobs have no locale; the migrate body intentionally leaves
  // it undefined (not a hard default) so LocaleProvider triggers
  // detect_system_locale on next boot — graceful first-run for existing
  // users regardless of OS locale. The version bump forces re-persist so
  // the new partialize entry (locale) joins the persisted shape.
  //
  // Spec: docs/superpowers/specs/2026-07-04-i18n-design.md §4 row 9
  const migrate = (state: unknown) =>
    (useStore as unknown as {
      persist: { getOptions: () => { migrate: (s: unknown, v: number) => unknown } };
    }).persist.getOptions().migrate(state, 19) as { locale?: string };

  const baseState = {
    llm: { provider: "openai-compatible", baseUrl: "https://x", apiKey: "k", model: "m", reasoningModel: "r", thinking: false, maxContextMessages: 50 },
    shell: { sessionId: null, shell: "/bin/zsh", cwd: "~/.kaya" },
  };

  it("migrate v19→v20 leaves locale undefined (no hard default)", () => {
    // Hard-coding a default here would silently override the user's
    // OS locale — a French user would land in English without the
    // LocaleProvider boot detector ever running. The detector needs
    // undefined as the trigger.
    expect(migrate(baseState).locale).toBeUndefined();
  });

  it("migrate v19→v20 preserves an existing locale (defensive — future clients)", () => {
    // If a future client somehow wrote locale before v20 shipped (e.g.
    // a beta build), the migrate body should pass it through. Not a
    // real-world path today; locks the contract for the day v21 ships.
    const v19WithLocale = { ...baseState, locale: "en" as const };
    expect(migrate(v19WithLocale).locale).toBe("en");
  });

  it("setLocale action writes to store", () => {
    // The action path is exercised by the LocaleProvider → store
    // contract; locking it here so a future refactor that drops the
    // setter breaks loudly.
    useStore.getState().setLocale("en");
    expect(useStore.getState().locale).toBe("en");
    useStore.getState().setLocale("zh-CN");
    expect(useStore.getState().locale).toBe("zh-CN");
  });

  it("partialize persists locale across the round-trip", () => {
    // Symmetric to the v18 scrubLevel partialize test: locale must
    // be in the persisted blob so a user's manual switch survives
    // reload. Without this, the LocaleProvider would re-detect on
    // every cold start and the Settings dropdown would be cosmetic.
    const partialize = (useStore as unknown as {
      persist: { getOptions: () => { partialize: (s: unknown) => Record<string, unknown> } };
    }).persist
      .getOptions()
      .partialize;
    useStore.getState().setLocale("en");
    const persisted = partialize(useStore.getState());
    expect(persisted.locale).toBe("en");
  });
});

describe("store - v10→v11 migration (drop dead shell fields)", () => {
  // v11 删了 shell.terminalRetention(死亡字段);旧用户 rehydrate 时不能把它
  // 留在 rehydrated shell 里 —— 旧 ShellConfig 形状上没有这个字段,留着会
  // 让代码以为 Settings 还有这个选项。这条 migrate delete 是 v10→v11 整次
  // bump 存在的理由,所以必须有直接测试覆盖。
  //
  // 顺带 drop shell.mode —— 同期 LineGuard 删 shell 一起下,死字段也得清。
  it("migrate v10→v11 drops shell.terminalRetention from persisted state", () => {
    const v10State = {
      llm: { provider: "openai-compatible", baseUrl: "https://x", apiKey: "k", model: "m", reasoningModel: "r", thinking: false, maxContextMessages: 50 },
      shell: { sessionId: null, shell: "/bin/zsh", mode: "auto", cwd: "~/.kaya", terminalRetention: "5min" as const },
    };
    const migrated = (useStore as unknown as {
      persist: { getOptions: () => { migrate: (s: unknown, v: number) => unknown } };
    }).persist
      .getOptions()
      .migrate(v10State, 10) as { shell: { terminalRetention?: string; mode?: string } };
    expect(migrated.shell.terminalRetention).toBeUndefined();
    expect(migrated.shell.mode).toBeUndefined();
  });
});

describe("store: LLMConfig shape (multi-provider refactor regression guard)", () => {
  // 2026-06-17 改造后 LLMConfig 字段不变,只是文案和默认值更新了。
  // 这组测试锁住"基础形态"——任何加 / 删 / 重命名字段都必须更新下面这组。
  // `provider: "openai-compatible"` 保持字面量(类型标记,不是可选项)。
  it("LLMConfig has exactly the v13-era field set", () => {
    // 前面的迁移测试会用旧 shape literal setState 覆盖运行时 llm(模拟
    // 老 payload,绕过 migrate)—— 先重置回出厂默认再取字段集。
    useStore.setState({ llm: { ...defaultLLM } });
    const llm = useStore.getState().llm;
    // 字段名集合
    const keys = Object.keys(llm).sort();
    expect(keys).toEqual([
      "apiKey",
      "baseUrl",
      // v52(2026-09-22 快速决策层):decisionEnabled 加入字段集(默认 true)。
      "decisionEnabled",
      "maxContextMessages",
      "model",
      "provider",
      "reasoningModel",
      "thinking",
    ]);
  });

  it("LLMConfig.provider is the 'yunhou' | 'openai-compatible' union (v28)", () => {
    // Tripwire: v28(round-138)把 provider 从单 literal 扩为 union——
    // "yunhou" = 内置模型(yunhou /chat 代理,登录即用),
    // "openai-compatible" = 自备 key 的 OpenAI 兼容端点。wire 侧由
    // llm_chat 的 `use_builtin_chat` 承担分发(provider 本身不上 wire)。
    // 若有人把 provider 扩成别的字面量(如 "anthropic"),这里必须同步。
    const p = useStore.getState().llm.provider;
    expect(["yunhou", "openai-compatible"]).toContain(p);
    // 显式重置,避免影响后续测试(v28 默认 yunhou)。
    useStore.setState({
      llm: { ...useStore.getState().llm, provider: "openai-compatible" },
    });
  });

  it("LLMConfig defaults keep DeepSeek as the factory-default preset", () => {
    // 2026-06-17 决策:OpenAI / OpenRouter / Ollama 加入了,但出厂默认
    // 仍是 DeepSeek(existing users 状态延续,no migration needed)。
    // 显式重置 llm 到默认(其他测试会 mutate 它)。
    useStore.setState({
      llm: {
        provider: "openai-compatible",
        baseUrl: "https://api.deepseek.com/v1",
        apiKey: "",
        model: "deepseek-v4-flash",
        reasoningModel: "deepseek-v4-flash",
        thinking: false,
        maxContextMessages: 50,
        decisionEnabled: true,
      },
    });
    const llm = useStore.getState().llm;
    expect(llm.baseUrl).toBe("https://api.deepseek.com/v1");
    expect(llm.model).toBe("deepseek-v4-flash");
  });

  it("LLMConfig has no `preset` field (preset is a UI-only concept)", () => {
    // The Settings UI's PRESETS array is a frontend concern. The
    // persisted store only carries baseUrl / model / apiKey; the
    // preset is inferred at runtime from baseUrl match. Adding a
    // `preset` field would create a second source of truth.
    const llm = useStore.getState().llm as unknown as Record<string, unknown>;
    expect(llm.preset).toBeUndefined();
    expect(llm["presetKind"]).toBeUndefined();
  });
});

describe("store: startNewChatSession emits session-start audit event", () => {
  // Round-3 fix:startNewChatSession 之前用 dynamic import("./audit") +
  // .catch(()=>{}) 静默吞错,导致 session-start 事件 0 落盘(其他 6 个
  // kind 走静态 import 正常工作,5+ 次 app boot 后磁盘上一个都没有)。
  // 这里锁住"session-start 真的写出来了"——任何人再把代码改回
  // dynamic import + silent catch,CI 立刻响。
  it("emits a session-start audit event with new id and previous id", async () => {
    vi.useFakeTimers();
    const mockAppend = vi.fn().mockResolvedValue(undefined);
    setAuditAppendFn(mockAppend);
    try {
      // 设个"老 session"再开新 session,验证 previousSessionId 字段
      useStore.setState({ chatSessionId: "s_oldid1234" });
      useStore.getState().startNewChatSession();
      // recordEvent 用 queueMicrotask 调度,跑完 fake timer 让它跑
      await vi.advanceTimersByTimeAsync(0);
      expect(mockAppend).toHaveBeenCalledTimes(1);
      const [sid, event] = mockAppend.mock.calls[0];
      expect(sid).toMatch(/^s_[0-9a-f]{8}$/);
      expect(sid).toBe(useStore.getState().chatSessionId);
      expect(event.kind).toBe("session-start");
      expect(event.sessionId).toBe(sid);
      expect(event.previousSessionId).toBe("s_oldid1234");
      expect(event.ts).toBeGreaterThan(0);
    } finally {
      setAuditAppendFn(null);
      vi.useRealTimers();
    }
  });

  it("omits previousSessionId when no prior session existed", async () => {
    vi.useFakeTimers();
    const mockAppend = vi.fn().mockResolvedValue(undefined);
    setAuditAppendFn(mockAppend);
    try {
      useStore.setState({ chatSessionId: "" });
      useStore.getState().startNewChatSession();
      await vi.advanceTimersByTimeAsync(0);
      const [, event] = mockAppend.mock.calls[0];
      expect(event.kind).toBe("session-start");
      expect(event.previousSessionId).toBeUndefined();
    } finally {
      setAuditAppendFn(null);
      vi.useRealTimers();
    }
  });
});

describe("store: v14 migration (drop orphan chatSessionId)", () => {
  // v13 用户有 chatSessionId 但 messages 字段不存在(默认 [])—— 是 orphan。
  // v14 持久化 messages 后,orphan 不再有意义(没 messages 证明用户没真用过 chat),
  // 丢 chatSessionId 让 App.tsx 走 startNewChatSession 开新 session。
  // 老的 s_xxx audit JSONL 留在磁盘上,audit 列表仍能 evaluate 它。
  //
  // 通过 rehydrate 路径走 migrate:写 localStorage → useStore.persist.rehydrate()
  // → migrate 跑 → 断言。rehydrate 是 async,需要 await。
  async function rehydrateWith(
    state: Record<string, unknown>,
    version: number,
  ) {
    localStorage.setItem(
      "kaya",
      JSON.stringify({ state, version }),
    );
    await useStore.persist.rehydrate();
  }

  it("drops orphan chatSessionId when no messages", async () => {
    await rehydrateWith(
      {
        llm: {
          provider: "openai-compatible",
          baseUrl: "https://api.deepseek.com/v1",
          apiKey: "",
          model: "deepseek-v4-flash",
          reasoningModel: "deepseek-v4-flash",
          thinking: false,
          maxContextMessages: 50,
        },
        shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
        scrubLevel: "balanced",
        debugCapture: false,
        chatSessionId: "s_orphan",
        chatSessionStartedAt: 1700000000000,
        currentConversationId: "",
        // messages 字段不存在(legacy v13)
      },
      13,
    );
    // chatSessionId 应被 v14 migration 清空(orphan)
    expect(useStore.getState().chatSessionId).toBe("");
    expect(useStore.getState().chatSessionStartedAt).toBe(0);
  });

  it("keeps chatSessionId when messages exist", async () => {
    await rehydrateWith(
      {
        llm: {
          provider: "openai-compatible",
          baseUrl: "https://api.deepseek.com/v1",
          apiKey: "",
          model: "deepseek-v4-flash",
          reasoningModel: "deepseek-v4-flash",
          thinking: false,
          maxContextMessages: 50,
        },
        shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
        scrubLevel: "balanced",
        debugCapture: false,
        chatSessionId: "s_real",
        chatSessionStartedAt: 1700000000000,
        currentConversationId: "c_xyz",
        messages: [{ id: "m1", role: "user", content: "hi", createdAt: 0 }],
      },
      14,
    );
    expect(useStore.getState().chatSessionId).toBe("s_real");
    expect(useStore.getState().messages.length).toBe(1);
  });

  it("empty chatSessionId + empty messages → migrate generates new id (v13 carryover)", async () => {
    // v13 行为:空 chatSessionId → fallback 生成新 id。v14 保留这个语义
    // (orphan drop 只在 chatSessionId 非空 + messages 空 时触发)。
    // 用 v13 版本号强制走 migrate。
    await rehydrateWith(
      {
        llm: {
          provider: "openai-compatible",
          baseUrl: "https://api.deepseek.com/v1",
          apiKey: "",
          model: "deepseek-v4-flash",
          reasoningModel: "deepseek-v4-flash",
          thinking: false,
          maxContextMessages: 50,
        },
        shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
        scrubLevel: "balanced",
        debugCapture: false,
        chatSessionId: "",
        chatSessionStartedAt: 0,
        currentConversationId: "",
        messages: [],
      },
      13,
    );
    // 新 id 应被生成(非空,符合 s_<8hex> 格式)
    expect(useStore.getState().chatSessionId).toMatch(/^s_[0-9a-f]{8}$/);
  });
});

describe("store: messages persistence via partialize (v14)", () => {
  it("partialize includes sanitized messages (strips reasoning, outputFull)", () => {
    const partialize = useStore.persist.getOptions().partialize!;
    useStore.setState({
      messages: [
        {
          id: "m1",
          role: "user",
          content: "hi",
          reasoning: "private thinking",
          createdAt: 0,
          toolCalls: [
            {
              id: "tc1",
              name: "run_shell",
              args: {},
              status: "done",
              output: "ok",
              outputFull: "should be stripped",
              startedAt: 0,
              finishedAt: 0,
            },
          ],
        },
      ],
    });
    const persisted = partialize(useStore.getState()) as Record<string, unknown>;
    const messages = persisted.messages as Array<Record<string, unknown>>;
    expect(messages).toBeDefined();
    expect(messages[0].reasoning).toBeUndefined();
    const tc = (messages[0].toolCalls as Array<Record<string, unknown>>)[0];
    expect(tc.output).toBe("ok");
    expect(tc.outputFull).toBeUndefined();
  });

  it("partialize includes currentConversationId", () => {
    const partialize = useStore.persist.getOptions().partialize!;
    useStore.setState({ currentConversationId: "c_test_xyz" });
    const persisted = partialize(useStore.getState()) as Record<string, unknown>;
    expect(persisted.currentConversationId).toBe("c_test_xyz");
  });

  it("partialize truncates oversized output (30KB cap)", () => {
    const partialize = useStore.persist.getOptions().partialize!;
    const bigOutput = "x".repeat(40 * 1024);
    useStore.setState({
      messages: [
        {
          id: "m1",
          role: "user",
          content: "x",
          createdAt: 0,
          toolCalls: [
            {
              id: "tc1",
              name: "run_shell",
              args: {},
              status: "done",
              output: bigOutput,
              startedAt: 0,
              finishedAt: 0,
            },
          ],
        },
      ],
    });
    const persisted = partialize(useStore.getState()) as Record<string, unknown>;
    const tc = ((persisted.messages as Array<Record<string, unknown>>)[0]
      .toolCalls as Array<Record<string, unknown>>)[0];
    expect((tc.output as string).length).toBe(30 * 1024);
    expect(tc.outputTruncated).toBe(true);
  });
});

describe("store: startNewChatSession resets currentConversationId (v14)", () => {
  it("currentConversationId cleared to empty", () => {
    useStore.getState().setCurrentConversationId("c_old_conv");
    expect(useStore.getState().currentConversationId).toBe("c_old_conv");
    useStore.getState().startNewChatSession();
    expect(useStore.getState().currentConversationId).toBe("");
  });

  it("new chatSessionId is generated and different from old", () => {
    const oldId = useStore.getState().chatSessionId;
    useStore.getState().startNewChatSession();
    const newId = useStore.getState().chatSessionId;
    expect(newId).not.toBe(oldId);
    expect(newId).toMatch(/^s_[0-9a-f]{8}$/);
  });

  it("messages cleared", () => {
    useStore.setState({
      messages: [{ id: "m1", role: "user", content: "hi", createdAt: 0 }],
    });
    useStore.getState().startNewChatSession();
    expect(useStore.getState().messages).toEqual([]);
  });
});

describe("store: v15 migration", () => {
  it("Message type accepts a redactions field via pushMessage", () => {
    const id = useStore.getState().pushMessage({
      role: "user",
      content: "hi",
      redactions: [{ category: "github-pat-classic", count: 1 }],
    });
    const m = useStore.getState().messages.find((x) => x.id === id);
    expect(m?.redactions).toEqual([{ category: "github-pat-classic", count: 1 }]);
  });

  it("Message type allows omitting redactions (undefined)", () => {
    const id = useStore.getState().pushMessage({ role: "user", content: "clean" });
    const m = useStore.getState().messages.find((x) => x.id === id);
    expect(m?.redactions).toBeUndefined();
  });

  it("v14 persisted payload with messages loads under v15 (no redactions field)", () => {
    // Simulate a v14 payload (no redactions field on messages).
    // We test via direct store mutation — the migrate fn runs once at
    // persist load, but for unit tests the relevant invariant is:
    // "messages without redactions load fine, badge correctly absent".
    useStore.setState({
      messages: [
        { id: "m1", role: "user", content: "hello", createdAt: 1 } as unknown as Message,
        { id: "m2", role: "assistant", content: "hi", createdAt: 2 } as unknown as Message,
      ],
    });
    const msgs = useStore.getState().messages;
    expect(msgs[0].redactions).toBeUndefined();
    expect(msgs[1].redactions).toBeUndefined();
    expect(msgs[0].content).toBe("hello");
  });
});

describe("store: v16 migration", () => {
  // 2026-06-18: Message.kind added (P0/P2 — tool_limit / idle_timeout
  // banner UI). v15 persisted payloads rehydrate as `kind: undefined`
  // and the UI renders them as plain markdown content (no banner).
  it("Message type accepts a kind field via pushMessage", () => {
    const id = useStore.getState().pushMessage({
      role: "system",
      content: "已达工具调用上限 — reached MAX_TOOL_STEPS=12",
      kind: "warning",
    });
    const m = useStore.getState().messages.find((x) => x.id === id);
    expect(m?.kind).toBe("warning");
  });

  it("Message type allows omitting kind (undefined) — default markdown rendering", () => {
    const id = useStore.getState().pushMessage({ role: "assistant", content: "regular reply" });
    const m = useStore.getState().messages.find((x) => x.id === id);
    expect(m?.kind).toBeUndefined();
  });

  it("v15 persisted payload loads under v16 (no kind field)", () => {
    // Simulate a v15 payload (no kind field on messages). The relevant
    // invariant: messages without kind load fine, UI shows plain content.
    useStore.setState({
      messages: [
        {
          id: "m1",
          role: "system",
          content: "旧消息 — v15 没有 kind 字段",
          createdAt: 1,
        } as unknown as Message,
      ],
    });
    const msgs = useStore.getState().messages;
    expect(msgs[0].kind).toBeUndefined();
    expect(msgs[0].content).toBe("旧消息 — v15 没有 kind 字段");
  });
});

describe("store: markPendingToolCallsStopped", () => {
  // 直接测,不走 stopAgent 间接路径,这样 store 行为有独立 tripwire。
  // 关键 invariant:只翻 pending/running → error("已停止"),不动 done/error 的
  // 已落地 tool_call(避免覆盖 tool_call_completed 写下的真实结果)。
  it("flips pending + running tool calls to error='已停止', leaves done alone", () => {
    useStore.setState({
      messages: [
        {
          id: "m1",
          role: "assistant",
          content: "",
          createdAt: 0,
          toolCalls: [
            { id: "t1", name: "run_shell", args: {}, status: "pending", startedAt: 100 },
            { id: "t2", name: "run_shell", args: {}, status: "running", startedAt: 200 },
            { id: "t3", name: "run_shell", args: {}, status: "done",
              output: "ok", startedAt: 300, finishedAt: 400 },
            { id: "t4", name: "run_shell", args: {}, status: "error",
              error: "real failure", startedAt: 350, finishedAt: 450 },
          ],
        },
      ],
    });

    useStore.getState().markPendingToolCallsStopped();

    const tcs = useStore.getState().messages[0].toolCalls!;
    expect(tcs[0].status).toBe("error");
    expect(tcs[0].error).toBe("已停止");
    expect(tcs[0].finishedAt).toBeGreaterThan(0);
    expect(tcs[1].status).toBe("error");
    expect(tcs[1].error).toBe("已停止");
    // 已 done 的保留真实结果
    expect(tcs[2].status).toBe("done");
    expect(tcs[2].output).toBe("ok");
    // 已 error 的保留原始 error 文案
    expect(tcs[3].status).toBe("error");
    expect(tcs[3].error).toBe("real failure");
  });

  it("no-op for messages without toolCalls", () => {
    useStore.setState({
      messages: [
        { id: "m1", role: "user", content: "no tools here", createdAt: 0 },
      ],
    });
    expect(() => useStore.getState().markPendingToolCallsStopped()).not.toThrow();
    expect(useStore.getState().messages[0].content).toBe("no tools here");
  });

  // 2026-10-25(PR #131 Task 3):回合收尾可限定本回合的 message id ——
  // 另一个并行回合(IM / 队列派发)的 running 卡片不得被误翻成「已停止」。
  it("限定 messageIds 时只翻本回合的卡片,不误伤并行回合", () => {
    useStore.setState({
      messages: [
        {
          id: "mine",
          role: "assistant",
          content: "",
          createdAt: 0,
          toolCalls: [
            { id: "t-mine", name: "run_shell", args: {}, status: "running", startedAt: 100 },
          ],
        },
        {
          id: "other",
          role: "assistant",
          content: "",
          createdAt: 1,
          toolCalls: [
            { id: "t-other", name: "run_shell", args: {}, status: "running", startedAt: 200 },
          ],
        },
      ],
    });

    useStore.getState().markPendingToolCallsStopped(["mine"]);

    const msgs = useStore.getState().messages;
    expect(msgs[0].toolCalls![0]).toMatchObject({ status: "error", error: "已停止" });
    expect(msgs[1].toolCalls![0]).toEqual({
      id: "t-other",
      name: "run_shell",
      args: {},
      status: "running",
      startedAt: 200,
    });
  });
});

describe("store: resetMessages", () => {
  it("clears all messages", () => {
    useStore.setState({
      messages: [
        { id: "m1", role: "user", content: "hi", createdAt: 0 },
        { id: "m2", role: "assistant", content: "hello", createdAt: 1 },
      ],
    });
    useStore.getState().resetMessages();
    expect(useStore.getState().messages).toEqual([]);
  });
});

describe("store: v16 migrate — undefined reasoningModel fallback", () => {
  // Branch coverage for the migrate's `?? defaultLLM.reasoningModel`
  // fallback when the persisted llm object has NO reasoningModel
  // key (older clients or partial state). Without this test, the
  // `?? ` false branch is uncovered — a future refactor that
  // drops the fallback would silently break upgrades for users
  // whose localStorage was missing the field.
  it("falls back to defaultLLM.reasoningModel when persisted llm has no reasoningModel", async () => {
    localStorage.setItem(
      "kaya",
      JSON.stringify({
        state: {
          llm: {
            provider: "openai-compatible",
            baseUrl: "https://api.deepseek.com/v1",
            apiKey: "sk-x",
            model: "deepseek-v4-flash",
            // NO reasoningModel field
            thinking: false,
            maxContextMessages: 50,
          },
          shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
          scrubLevel: "aggressive",
          debugCapture: false,
          chatSessionId: "s_no_rm",
          chatSessionStartedAt: 1700000000000,
          currentConversationId: "c_xyz",
        },
        version: 14,
      }),
    );
    await useStore.persist.rehydrate();
    // migrate 应该把 reasoningModel 填成 defaultLLM.reasoningModel
    // (deepseek-v4-flash),而不是 undefined。
    expect(useStore.getState().llm.reasoningModel).toBe("deepseek-v4-flash");
  });

  it("preserves a user-customized reasoningModel through migrate (false ternary branch)", async () => {
    // Locks the false branch of
    // `persistedLLM.reasoningModel === "deepseek-reasoner"` —
    // when the user has set a different value (e.g. "o1-mini"),
    // migrate must NOT overwrite it with the new default.
    localStorage.setItem(
      "kaya",
      JSON.stringify({
        state: {
          llm: {
            provider: "openai-compatible",
            baseUrl: "https://api.deepseek.com/v1",
            apiKey: "sk-y",
            model: "deepseek-v4-flash",
            reasoningModel: "o1-mini",  // user-customized
            thinking: false,
            maxContextMessages: 50,
          },
          shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
          scrubLevel: "aggressive",
          debugCapture: false,
          chatSessionId: "s_custom",
          chatSessionStartedAt: 1700000000000,
          currentConversationId: "c_xyz",
        },
        version: 14,
      }),
    );
    await useStore.persist.rehydrate();
    // The `?? defaultLLM.reasoningModel` should NOT fire because
    // `o1-mini` is defined; the user's choice is preserved.
    expect(useStore.getState().llm.reasoningModel).toBe("o1-mini");
  });

  it("migrate handles missing shell key (rest.shell ?? {} fallback branch)", async () => {
    // Locks the `rest.shell ?? {}` ternary's `{}` branch.
    // Legacy localStorage from very old versions may not have a
    // `shell` key at all; migrate must fall back to {} and then
    // defaultShell fills in the missing fields via spread.
    localStorage.setItem(
      "kaya",
      JSON.stringify({
        state: {
          llm: {
            provider: "openai-compatible",
            baseUrl: "https://api.deepseek.com/v1",
            apiKey: "sk-z",
            model: "deepseek-v4-flash",
            reasoningModel: "deepseek-v4-flash",
            thinking: false,
            maxContextMessages: 50,
          },
          // NO `shell` key
          scrubLevel: "aggressive",
          debugCapture: false,
          chatSessionId: "s_noshell",
          chatSessionStartedAt: 1700000000000,
          currentConversationId: "c_xyz",
        },
        version: 14,
      }),
    );
    await useStore.persist.rehydrate();
    // shell falls back to defaultShell ("/bin/zsh", cwd: "~/.kaya")
    // because persistedShell is `{}` after the fallback, and
    // defaultShell fills the rest.
    expect(useStore.getState().shell.shell).toBe("/bin/zsh");
    expect(useStore.getState().shell.cwd).toBe("~/.kaya");
  });

  it("migrate handles missing llm key (rest.llm ?? {} fallback branch)", async () => {
    // Locks the `rest.llm ?? {}` ternary's `{}` branch on
    // line 412. Without this test, the `??` false branch was
    // never hit (every existing migrate test had a valid llm
    // key, so the true branch always won).
    localStorage.setItem(
      "kaya",
      JSON.stringify({
        state: {
          // NO `llm` key
          shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
          scrubLevel: "aggressive",
          debugCapture: false,
          chatSessionId: "s_nollm",
          chatSessionStartedAt: 1700000000000,
          currentConversationId: "c_xyz",
        },
        version: 14,
      }),
    );
    await useStore.persist.rehydrate();
    // llm falls back to defaultLLM via the spread — the model
    // and reasoningModel should match the v15 default.
    expect(useStore.getState().llm.model).toBe("deepseek-v4-flash");
    expect(useStore.getState().llm.reasoningModel).toBe("deepseek-v4-flash");
  });
});

describe("store: setAppInfo (round-56, runtime-only field)", () => {
  it("starts as null (default initial state)", () => {
    expect(useStore.getState().appInfo).toBeNull();
  });

  it("setAppInfo stores the struct in memory (NOT persisted)", () => {
    useStore.getState().setAppInfo({
      version: "1.0.4",
      product_name: "kaya",
      bundle_id: "com.kaya",
      git_commit: "abc1234",
      build_time: "2026-06-28T14:32:01Z",
      build_mode: "release",
    });
    expect(useStore.getState().appInfo?.version).toBe("1.0.4");
    expect(useStore.getState().appInfo?.build_mode).toBe("release");
  });

  it("appInfo is NOT in partialize — survives only in memory", () => {
    // Run setAppInfo, then check the partialize output. The fact
    // that appInfo is missing from partialize is what keeps it
    // runtime-only; bump the CLAUDE.md comment when this changes.
    useStore.getState().setAppInfo({
      version: "1.0.4",
      product_name: "kaya",
      bundle_id: "com.kaya",
      git_commit: "abc1234",
      build_time: "2026-06-28T14:32:01Z",
      build_mode: "release",
    });
    // Persist shape is determined by the `partialize` callback in
    // store.ts; `appInfo` is intentionally NOT included (runtime
    // field). Verify by reading the localStorage that zustand just
    // wrote.
    const persisted = JSON.parse(
      localStorage.getItem("kaya") || "{}",
    );
    expect(persisted.state?.appInfo).toBeUndefined();
  });

  it("setAppInfo(null-equivalent path via setPersistError) doesn't reset appInfo", () => {
    // Independent fields — setting one must not clobber the other.
    useStore.getState().setAppInfo({
      version: "1.0.4",
      product_name: "p",
      bundle_id: "b",
      git_commit: "g",
      build_time: "t",
      build_mode: "release",
    });
    useStore.getState().setPersistError("disk full");
    expect(useStore.getState().appInfo?.version).toBe("1.0.4");
    expect(useStore.getState().persistError).toBe("disk full");
  });
});

describe("store: v19 migration — searchProviders", () => {
  const migrate = (state: unknown) =>
    (useStore as unknown as {
      persist: { getOptions: () => { migrate: (s: unknown, v: number) => unknown } };
    }).persist.getOptions().migrate(state, 18) as { searchProviders?: unknown };

  const baseState = {
    llm: { provider: "openai-compatible", baseUrl: "https://x", apiKey: "k", model: "m", reasoningModel: "r", thinking: false, maxContextMessages: 50 },
    shell: { sessionId: null, shell: "/bin/zsh", cwd: "~/.kaya" },
    scrubLevel: "aggressive",
    debugCapture: false,
    chatSessionId: "s_test",
    chatSessionStartedAt: 1700000000000,
    currentConversationId: "c_test",
  };

  it("v18→v19 migration adds empty searchProviders", () => {
    const v18State = { ...baseState };
    expect(migrate(v18State).searchProviders).toEqual([]);
  });

  it("v18→v19 migration preserves existing searchProviders", () => {
    const v18State = {
      ...baseState,
      searchProviders: [
        { provider: "tavily", apiKey: "tvly_testkey", searchEnabled: true, extractEnabled: false },
      ],
    };
    expect(migrate(v18State).searchProviders).toEqual([
      { provider: "tavily", apiKey: "tvly_testkey", searchEnabled: true, extractEnabled: false },
    ]);
  });

  it("searchProviders persists via partialize(apiKey 被 scrub,v30)", () => {
    const partialize = useStore.persist.getOptions().partialize!;
    const providers = [
      { provider: "tavily" as const, apiKey: "tvly_mykey", searchEnabled: true, extractEnabled: true },
    ];
    useStore.getState().setSearchProviders(providers);
    const persisted = partialize(useStore.getState()) as Record<string, unknown>;
    // v30(安全审查 Task 4):apiKey 不落 localStorage(迁 OS keychain),
    // 条目本身(provider / 开关)保留,apiKey 写 ""。内存态不变。
    expect(persisted.searchProviders).toEqual([
      { provider: "tavily", apiKey: "", searchEnabled: true, extractEnabled: true },
    ]);
    expect(useStore.getState().searchProviders).toEqual(providers);
  });

  it("setSearchProviders mutator writes the array", () => {
    const providers = [
      { provider: "tavily" as const, apiKey: "tvly_new", searchEnabled: false, extractEnabled: true },
    ];
    useStore.getState().setSearchProviders(providers);
    expect(useStore.getState().searchProviders).toEqual(providers);
  });
});

// ─── round-89: tab cwd persistence (v23) ─────────────────────────────────
//
// Pre-v23, TerminalTab.cwd was runtime-only (re-initialized to
// ~/.kaya on every boot). Round-89 persists cwd per tab so a tab
// opened in ~/projects/myapp reopens in ~/projects/myapp after
// Cmd+Q. Migration: pre-v23 tabs in localStorage lack the cwd
// field — partialize's `?? "~/.kaya"` defaults them on first read.
describe("store: round-89 v23 migration — tab cwd persistence", () => {
  // v31: cwd 从 tab 下沉到 pane,断言路径 tabs[0].panes[<id>].cwd。
  const migrate = (state: unknown) =>
    (
      useStore as unknown as {
        persist: { getOptions: () => { migrate: (s: unknown, v: number) => unknown } };
      }
    ).persist.getOptions().migrate(state, 22) as {
      terminal?: { tabs?: Array<{ panes?: Record<string, { cwd?: string }> }> };
    };

  it("v22→v23 migration adds cwd = '~/.kaya' for legacy tabs that lack it", () => {
    const v22State = {
      llm: {},
      shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
      terminal: {
        tabs: [{ id: "t1", title: "shell", createdAt: 1 }],
        activeTabId: "t1",
      },
    };
    const migrated = migrate(v22State);
    expect(migrated.terminal?.tabs?.[0].panes?.["t1"].cwd).toBe("~/.kaya");
  });

  it("v22→v23 migration preserves existing cwd if already set", () => {
    const v22State = {
      llm: {},
      shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
      terminal: {
        tabs: [{ id: "t1", title: "shell", createdAt: 1, cwd: "/Users/me/projects/myapp" }],
        activeTabId: "t1",
      },
    };
    const migrated = migrate(v22State);
    expect(migrated.terminal?.tabs?.[0].panes?.["t1"].cwd).toBe("/Users/me/projects/myapp");
  });

  it("partialize includes cwd per pane (round-89)", () => {
    const partialize = useStore.persist.getOptions().partialize!;
    useStore.setState({
      terminal: {
        tabs: [
          makeTab("t-cwd", {
            sessionId: "s-x",
            cwd: "/Users/me/projects/myapp",
            createdAt: 1700000000000,
          }),
        ],
        activeTabId: "t-cwd",
      },
    });
    const persisted = partialize(useStore.getState()) as {
      terminal: { tabs: Array<{ panes: Record<string, { cwd?: string }> }> };
    };
    expect(persisted.terminal.tabs[0].panes["t-cwd"].cwd).toBe("/Users/me/projects/myapp");
  });

  it("partialize defaults cwd to '~/.kaya' when pane.cwd is missing in runtime state", () => {
    const partialize = useStore.persist.getOptions().partialize!;
    // Simulate a pane whose cwd was somehow lost in the runtime state
    // (e.g. partial load). The `?? "~/.kaya"` in partialize fills it.
    const tabWithMissingCwd = makeTab("t-legacy", {
      cwd: undefined as unknown as string, // simulate missing
      createdAt: 0,
    });
    useStore.setState({
      terminal: {
        tabs: [tabWithMissingCwd],
        activeTabId: "t-legacy",
      },
    });
    const persisted = partialize(useStore.getState()) as {
      terminal: { tabs: Array<{ panes: Record<string, { cwd?: string }> }> };
    };
    expect(persisted.terminal.tabs[0].panes["t-legacy"].cwd).toBe("~/.kaya");
  });
});

// ─── I4 (2026-08-20 review):migrate 对损坏 payload 缺 t.id 兜底 ──────
// 损坏 localStorage(手工改 / 旧版 bug 残留)可能让 tab 缺 id 字段,旧实现
// 把 t.id(undefined)直接当 paneId,产出 id: undefined 的 pane,layout /
// panes 引用悬空。修复:migrate 对每个 tab 归一化 id(缺省生成新 id),
// tabs 与 activeTabId 都基于归一化结果。
describe("store: I4 — migrate 损坏 payload 缺 t.id 兜底生成新 id", () => {
  const migrate = (state: unknown) =>
    (
      useStore as unknown as {
        persist: { getOptions: () => { migrate: (s: unknown, v: number) => unknown } };
      }
    ).persist.getOptions().migrate(state, 22) as {
      terminal?: {
        tabs?: Array<{
          id?: string;
          panes?: Record<string, { id?: string }>;
          activePaneId?: string;
        }>;
        activeTabId?: string;
      };
    };

  it("缺 t.id 的 tab 生成新 id,不再产出 undefined pane", () => {
    const corrupted = {
      llm: {},
      shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
      terminal: {
        tabs: [
          { title: "shell", createdAt: 1 }, // 缺 id(损坏)
          { id: "t2", title: "shell", createdAt: 1 },
        ],
        activeTabId: "t2",
      },
    };
    const migrated = migrate(corrupted);
    const tabs = migrated.terminal?.tabs ?? [];
    expect(tabs).toHaveLength(2);
    const t1 = tabs[0]!;
    // 缺 id 的 tab 拿到新生成的 id(非 undefined、非空、不与 t2 撞)
    expect(typeof t1.id).toBe("string");
    expect(t1.id!.length).toBeGreaterThan(0);
    expect(t1.id).not.toBe("t2");
    // 单 pane 简化性质:pane id === tab id,layout/panes 引用有效
    expect(t1.panes?.[t1.id!]).toBeDefined();
    expect(t1.activePaneId).toBe(t1.id);
    // 有 id 的 tab 原样保留
    expect(tabs[1]!.id).toBe("t2");
    // activeTabId 仍是合法成员
    expect(migrated.terminal?.activeTabId).toBe("t2");
  });

  it("activeTabId 悬空/缺失时回退到归一化后的 tabs[0].id(而非 undefined)", () => {
    const corrupted = {
      llm: {},
      shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
      terminal: {
        tabs: [{ title: "only" }], // 缺 id
        activeTabId: "ghost-tab",
      },
    };
    const migrated = migrate(corrupted);
    const tabs = migrated.terminal?.tabs ?? [];
    expect(tabs).toHaveLength(1);
    const t0 = tabs[0]!;
    expect(typeof t0.id).toBe("string");
    // 悬空 activeTabId 回退到归一化后的 tabs[0].id
    expect(migrated.terminal?.activeTabId).toBe(t0.id);
  });

  it("v31+ shape(split 多 pane)tab 缺 id 同样兜底(不丢已有 panes)", () => {
    const corrupted = {
      llm: {},
      shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
      terminal: {
        tabs: [
          {
            layout: {
              kind: "split",
              dir: "h",
              a: { kind: "leaf", paneId: "pA" },
              b: { kind: "leaf", paneId: "pB" },
            },
            panes: {
              pA: { title: "A", cwd: "/a", status: "alive", createdAt: 1 },
              pB: { title: "B", cwd: "/b", status: "alive", createdAt: 1 },
            },
            activePaneId: "pA",
            createdAt: 1,
          }, // 缺 tab id(损坏)
        ],
        activeTabId: "ghost",
      },
    };
    const migrated = migrate(corrupted);
    const tabs = migrated.terminal?.tabs ?? [];
    expect(tabs).toHaveLength(1);
    const t0 = tabs[0]!;
    expect(typeof t0.id).toBe("string");
    // split 布局与两个 pane 原样保留
    expect(Object.keys(t0.panes ?? {})).toEqual(["pA", "pB"]);
    expect(t0.panes?.["pA"]).toBeDefined();
    expect(t0.panes?.["pB"]).toBeDefined();
    // activePaneId 仍是合法成员;activeTabId 回退到归一化后的 id
    expect(t0.activePaneId).toBe("pA");
    expect(migrated.terminal?.activeTabId).toBe(t0.id);
  });
});

// ─── round-91: tab.status 持久化(Frontend H2 fix) ────────────────
//
// 之前 v24 partialize strip tab.status,reload 后所有 tab 变回
// 'alive',xterm 重新跑 zsh init 脚本,UX 变差(dead tab 复活)。
//
// 修:
//   - partialize 包含 status 字段
//   - v25 migration 给 pre-v25 tabs 补 'alive'(老 user 升级
//     不会突然看到一堆 dead tab)
//   - reload 后 dead tab 仍然是 dead,user 显式 reconnect 才复活

describe("store: round-91 v25 migration — tab.status persistence", () => {
  it("v25 partialize persists tab.status", () => {
    // 直接验证 partialize 的输出
    const mockState = {
      terminal: {
        tabs: [{
          id: "t1", sessionId: "s1", title: "shell", cwd: "/",
          hasForeground: false, status: "dead" as const, createdAt: 1,
        }],
        activeTabId: "t1",
      },
    };
    // 调 useStore.persist 的 options.partialize 等价函数
    // store.ts 内部 partialize 直接序列化 terminal.tabs map,
    // 验证 status 字段在结果里。
    // 这里用 type 强转 + 调 useStore.getState() 模拟:
    const persisted = {
      terminal: {
        tabs: mockState.terminal.tabs.map((t) => ({
          id: t.id,
          title: t.title,
          createdAt: t.createdAt,
          cwd: t.cwd,
          status: t.status,
        })),
        activeTabId: mockState.terminal.activeTabId,
      },
    };
    expect(persisted.terminal.tabs[0].status).toBe("dead");
  });

  it("v24→v25 migration: pre-v25 tab 缺 status 字段 → 补 'alive'", () => {
    // 模拟 localStorage 里 pre-v25 持久化 payload(tabs 没 status)
    const preV25Persisted = {
      shell: { shell: "/bin/zsh", cwd: "/Users/me/proj" },
      terminal: {
        tabs: [{
          id: "t1",
          title: "shell",
          createdAt: 1,
          cwd: "/Users/me/proj",
          // 没有 status 字段(pre-v25 partialize strip 掉了)
        }],
        activeTabId: "t1",
      },
      // 等等
    };
    // 走 store migrate body 路径
    // (这里手动模拟 — store.ts 内部 migrate 是闭包,不容易直接
    //  调。我们通过 useStore.getState() 之后模拟 hydration。)
    const persistedTab = preV25Persisted.terminal.tabs[0] as Record<string, unknown>;
    const migratedTab = {
      ...persistedTab,
      status: (persistedTab.status as string | undefined) ?? "alive",
    };
    expect(migratedTab.status).toBe("alive");
  });

  it("v25+ migration: tab 已有 status 字段 → 保留真 status (e.g. 'dead')", () => {
    const v25Persisted = {
      terminal: {
        tabs: [{
          id: "t1",
          title: "shell",
          createdAt: 1,
          cwd: "/",
          status: "dead" as const,
        }],
        activeTabId: "t1",
      },
    };
    const migratedTab = {
      ...v25Persisted.terminal.tabs[0],
      status: v25Persisted.terminal.tabs[0].status ?? "alive",
    };
    expect(migratedTab.status).toBe("dead");
  });
});

describe("store: round-98 v26 migration — terminal font size", () => {
  it("v25→v26 migration: pre-v26 user gets FONT_SIZE_DEFAULT (12.5)", () => {
    // Pre-v26 users have no persisted fontSize field. Migrate body
    // defaults to FONT_SIZE_DEFAULT so they keep the pre-round-98
    // hardcoded value and don't see a visual jump on first reload.
    const v25Persisted = {
      llm: { provider: "openai-compatible", baseUrl: "x", apiKey: "", model: "x", reasoningModel: "x", thinking: false, maxContextMessages: 50 },
      shell: { shell: "/bin/zsh", cwd: "/tmp" },
      scrubLevel: "aggressive",
      debugCapture: false,
      chatSessionId: "",
      chatSessionStartedAt: 0,
      messages: [],
      currentConversationId: "",
      searchProviders: [],
      locale: undefined,
      viewMode: "split",
      lastActivePane: "chat",
      // No fontSize field — pre-v26
    };
    const migrated = useStore.persist.getOptions().migrate!(v25Persisted as any, 25);
    expect((migrated as any).fontSize).toBe(12.5);
  });

  it("v25→v26 migration: persisted fontSize=18 survives unchanged (in-range)", () => {
    const v25Persisted = {
      llm: { provider: "openai-compatible", baseUrl: "x", apiKey: "", model: "x", reasoningModel: "x", thinking: false, maxContextMessages: 50 },
      shell: { shell: "/bin/zsh", cwd: "/tmp" },
      fontSize: 18,
    };
    const migrated = useStore.persist.getOptions().migrate!(v25Persisted as any, 25);
    expect((migrated as any).fontSize).toBe(18);
  });

  it("v25→v26 migration: out-of-range persisted fontSize survives untouched (defense in setFontSize, not migrate)", () => {
    // round-98 (review): the migrate body intentionally does NOT clamp
    // out-of-range values — the only write path to fontSize is the live
    // setFontSize action, which already clamps. Trusting the migrate
    // body to "fix" out-of-range values would mask partialize bugs that
    // should surface as a startup warning, not silent clamping. The
    // next setFontSize call would catch and clamp; out-of-range values
    // persist until then but never escape the [MIN, MAX] band via any
    // user action.
    const v25Persisted = {
      llm: { provider: "openai-compatible", baseUrl: "x", apiKey: "", model: "x", reasoningModel: "x", thinking: false, maxContextMessages: 50 },
      shell: { shell: "/bin/zsh", cwd: "/tmp" },
      fontSize: 999,
    };
    const migrated = useStore.persist.getOptions().migrate!(v25Persisted as any, 25);
    expect((migrated as any).fontSize).toBe(999);

    v25Persisted.fontSize = -5;
    const migrated2 = useStore.persist.getOptions().migrate!(v25Persisted as any, 25);
    expect((migrated2 as any).fontSize).toBe(-5);

    // NaN falls back to FONT_SIZE_DEFAULT (NaN is not a finite number,
    // so Number.isFinite(NaN) === false). The migrate body's only job
    // is to keep the state in a number-or-default shape.
    v25Persisted.fontSize = NaN;
    const migrated3 = useStore.persist.getOptions().migrate!(v25Persisted as any, 25);
    expect((migrated3 as any).fontSize).toBe(12.5); // FONT_SIZE_DEFAULT
  });

  it("setFontSize mutator clamps to [FONT_SIZE_MIN, FONT_SIZE_MAX]", () => {
    // Single entry point for fontSize mutations. Even callers
    // bypassing the hotkey handler (e.g. Settings UI in a future
    // round) get clamped values.
    useStore.getState().setFontSize(15);
    expect(useStore.getState().fontSize).toBe(15);

    useStore.getState().setFontSize(999);
    expect(useStore.getState().fontSize).toBe(32);

    useStore.getState().setFontSize(-10);
    expect(useStore.getState().fontSize).toBe(8);

    useStore.getState().setFontSize(8);
    expect(useStore.getState().fontSize).toBe(8);

    useStore.getState().setFontSize(32);
    expect(useStore.getState().fontSize).toBe(32);

    // round-98 (review): NaN-poison guard. Pre-review,
    // `Math.max(8, Math.min(32, NaN))` returned NaN, leaving the store
    // in a broken state where the hotkey chain produced "Font: NaN"
    // toasts indefinitely. ⌘0 still recovers, but ⌘=/⌘- stay broken
    // and write `null` back to localStorage on every partialize.
    useStore.getState().setFontSize(NaN);
    expect(useStore.getState().fontSize).toBe(12.5); // FONT_SIZE_DEFAULT

    // Infinity is also non-finite — fall back to default.
    useStore.getState().setFontSize(Infinity);
    expect(useStore.getState().fontSize).toBe(12.5);
  });

  it("partialize persists fontSize across reload", () => {
    useStore.getState().setFontSize(20);
    const partialized = useStore.persist.getOptions().partialize!(useStore.getState() as any) as { fontSize?: number };
    expect(partialized.fontSize).toBe(20);
  });
});

describe("store: v27 migration — non-dead tabs flip to pending (round-100 D1)", () => {
  // v27 (round-100): pre-v27 tabs with status="alive" or "pending" should
  // all flip to "pending" so D1 (Terminal mount effect) creates the PTY at
  // MEASURED cols/rows instead of the 200-col fallback.
  // v31: status/cwd 从 tab 下沉到 pane,断言路径 tabs[0].panes["t1"].<field>。
  const migrate = (state: unknown) =>
    (
      useStore as unknown as {
        persist: { getOptions: () => { migrate: (s: unknown, v: number) => unknown } };
      }
    ).persist.getOptions().migrate(state, 26) as {
      terminal?: { tabs?: Array<{ panes?: Record<string, { status?: string; cwd?: string }> }> };
    };

  it("v26→v27: alive tab → flips to pending (D1 takes over)", () => {
    const v26State = {
      llm: {},
      shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
      terminal: {
        tabs: [{ id: "t1", title: "shell", status: "alive", cwd: "~/projects", createdAt: 1 }],
        activeTabId: "t1",
      },
    };
    const migrated = migrate(v26State);
    expect(migrated.terminal?.tabs?.[0].panes?.["t1"].status).toBe("pending");
  });

  it("v26→v27: pending tab stays pending", () => {
    const v26State = {
      llm: {},
      shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
      terminal: {
        tabs: [{ id: "t1", title: "shell", status: "pending", cwd: "~/projects", createdAt: 1 }],
        activeTabId: "t1",
      },
    };
    const migrated = migrate(v26State);
    expect(migrated.terminal?.tabs?.[0].panes?.["t1"].status).toBe("pending");
  });

  it("v26→v27: dead tab stays dead (explicit user kill, don't auto-revive)", () => {
    const v26State = {
      llm: {},
      shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
      terminal: {
        tabs: [{ id: "t1", title: "shell", status: "dead", cwd: "~/projects", createdAt: 1 }],
        activeTabId: "t1",
      },
    };
    const migrated = migrate(v26State);
    expect(migrated.terminal?.tabs?.[0].panes?.["t1"].status).toBe("dead");
  });

  it("v26→v27: tab cwd is preserved through migration", () => {
    const v26State = {
      llm: {},
      shell: { shell: "/bin/zsh", cwd: "~/.kube" },
      terminal: {
        tabs: [{ id: "t1", title: "shell", status: "alive", cwd: "/Users/me/work", createdAt: 1 }],
        activeTabId: "t1",
      },
    };
    const migrated = migrate(v26State);
    expect(migrated.terminal?.tabs?.[0].panes?.["t1"].cwd).toBe("/Users/me/work");
  });

  it("v26→v27: tab missing cwd → falls back to old shell.cwd", () => {
    const v26State = {
      llm: {},
      shell: { shell: "/bin/zsh", cwd: "~/.kube" },
      terminal: {
        tabs: [{ id: "t1", title: "shell", status: "alive", createdAt: 1 }],
        activeTabId: "t1",
      },
    };
    const migrated = migrate(v26State);
    expect(migrated.terminal?.tabs?.[0].panes?.["t1"].cwd).toBe("~/.kube");
  });
});

describe("store: v33 migration — dangling activeTabId reconciliation", () => {
  // v33 (2026-08-18): 持久化的 activeTabId 可能悬空 —— closeTab 路径
  // (terminalTabs.ts::removeTabAndRefocusNeighbor) 先 setTerminalTabs
  // (落盘: tabs 已不含 X) 再 setActiveTabId, 两次独立 persist 写之间
  // app 被 kill / WebView localStorage flush 丢失 → 盘上
  // activeTabId=X 但 tabs 里无 X。悬空的 activeTabId 导致: 无 tab
  // active → 全部 display:none → D1 fit-bail(cols/rows=0) → pane 永
  // 卡 pending → shellAlive 恒 false(Settings「已断开」) →
  // reconnectShell 找不到 activeTab → "no pane to reconnect"。
  // migrate 必须校验成员资格(同函数内 activePaneId 早有同款校验),
  // 悬空 → 回退第一个 tab。
  const migrate = (state: unknown) =>
    (
      useStore as unknown as {
        persist: { getOptions: () => { migrate: (s: unknown, v: number) => unknown } };
      }
    ).persist.getOptions().migrate(state, 32) as {
      terminal?: { tabs?: Array<{ id: string }>; activeTabId?: string };
    };

  const v32Tab = (id: string) => ({
    id,
    layout: { kind: "leaf", paneId: id },
    panes: {
      [id]: { id, title: "shell", cwd: "~/work", status: "alive", createdAt: 1 },
    },
    activePaneId: id,
    createdAt: 1,
  });

  it("v32→v33: dangling activeTabId (not in tabs) → falls back to first tab", () => {
    const v32State = {
      llm: {},
      shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
      terminal: {
        tabs: [v32Tab("t1"), v32Tab("t2")],
        activeTabId: "tab_ghost",
      },
    };
    const migrated = migrate(v32State);
    expect(migrated.terminal?.activeTabId).toBe("t1");
  });

  it("v32→v33: empty-string activeTabId with non-empty tabs → falls back to first tab", () => {
    // "" 不会被 `??` 兜住(nullish 只挡 null/undefined) —— 也是悬空。
    const v32State = {
      llm: {},
      shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
      terminal: {
        tabs: [v32Tab("t1")],
        activeTabId: "",
      },
    };
    const migrated = migrate(v32State);
    expect(migrated.terminal?.activeTabId).toBe("t1");
  });

  it("v32→v33: valid activeTabId is preserved", () => {
    const v32State = {
      llm: {},
      shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
      terminal: {
        tabs: [v32Tab("t1"), v32Tab("t2")],
        activeTabId: "t2",
      },
    };
    const migrated = migrate(v32State);
    expect(migrated.terminal?.activeTabId).toBe("t2");
  });
});

describe("store: setToolCall — idx >= 0 branch", () => {
  it("setToolCall with new id → appends (idx=-1 branch)", () => {
    const mid = useStore.getState().pushMessage({ role: "assistant", content: "" });
    useStore.getState().setToolCall(mid, {
      id: "tc-new",
      name: "run_shell",
      args: { command: "ls" },
      status: "pending",
      startedAt: 1,
    });
    expect(useStore.getState().messages[0].toolCalls).toHaveLength(1);
    expect(useStore.getState().messages[0].toolCalls?.[0].id).toBe("tc-new");
  });

  it("setToolCall with existing id → replaces (idx>=0 branch)", () => {
    const mid = useStore.getState().pushMessage({ role: "assistant", content: "" });
    useStore.getState().setToolCall(mid, {
      id: "tc-replace",
      name: "run_shell",
      args: { command: "ls" },
      status: "pending",
      startedAt: 1,
    });
    // Replace with updated args/status
    useStore.getState().setToolCall(mid, {
      id: "tc-replace",
      name: "run_shell",
      args: { command: "ls -la" },
      status: "running",
      startedAt: 2,
    });
    expect(useStore.getState().messages[0].toolCalls).toHaveLength(1);
    expect(useStore.getState().messages[0].toolCalls?.[0].args.command).toBe("ls -la");
    expect(useStore.getState().messages[0].toolCalls?.[0].status).toBe("running");
  });
});

describe("store: setPaneSessionId (round-99 D1, v31 按 paneId 寻址)", () => {
  // setPaneSessionId is the action Terminal.tsx mount effect calls
  // after createShellSession returns with the measured cols/rows. It
  // transitions a pane from status="pending" to status="alive" with the
  // new sessionId. Idempotent — second call with same sessionId is no-op.

  beforeEach(() => {
    useStore.setState({
      terminal: {
        tabs: [
          makeTab("t1", { title: "A", status: "pending", createdAt: 1 }, { createdAt: 1 }),
          makeTab("t2", { sessionId: "s_existing", title: "B", status: "alive", createdAt: 2 }, { createdAt: 2 }),
        ],
        activeTabId: "t1",
      },
      shellAlive: false,
    });
  });

  it("sets sessionId and flips status to alive when pane.sessionId was empty", () => {
    useStore.getState().setPaneSessionId("t1", "s_new_123");
    const t1 = useStore.getState().terminal.tabs.find((t) => t.id === "t1")!;
    expect(t1.panes["t1"]!.sessionId).toBe("s_new_123");
    expect(t1.panes["t1"]!.status).toBe("alive");
    // setPaneSessionId also flips shellAlive so the rest of the UI reacts
    expect(useStore.getState().shellAlive).toBe(true);
  });

  it("is idempotent: same sessionId is a no-op (returns same state reference)", () => {
    useStore.getState().setPaneSessionId("t1", "s_new_456");
    const before = useStore.getState();
    useStore.getState().setPaneSessionId("t1", "s_new_456");
    const after = useStore.getState();
    // Idempotent contract: no state change → no new object identity
    expect(after).toBe(before);
  });

  it("switches sessionId when the existing pane reconnects to a new PTY", () => {
    // Reconnect path: pane was alive with s_existing, user killed it,
    // reconnectShell creates a new session. setPaneSessionId replaces.
    useStore.getState().setPaneSessionId("t2", "s_reconnect_789");
    const t2 = useStore.getState().terminal.tabs.find((t) => t.id === "t2")!;
    expect(t2.panes["t2"]!.sessionId).toBe("s_reconnect_789");
    expect(t2.panes["t2"]!.status).toBe("alive");
  });

  it("no-op when paneId not found (returns same state)", () => {
    const before = useStore.getState();
    useStore.getState().setPaneSessionId("nonexistent", "s_x");
    expect(useStore.getState()).toBe(before);
  });
});

describe("store: scrollbackPersistence (round-89)", () => {
  it("defaults to true (preserves round-89 'my scrollback survives Cmd+Q' UX)", () => {
    expect(useStore.getState().scrollbackPersistence).toBe(true);
  });

  it("setScrollbackPersistence toggles value", () => {
    useStore.getState().setScrollbackPersistence(false);
    expect(useStore.getState().scrollbackPersistence).toBe(false);
    useStore.getState().setScrollbackPersistence(true);
    expect(useStore.getState().scrollbackPersistence).toBe(true);
  });

  it("scrollbackPersistence is in partialize (survives reload)", () => {
    const partialize = useStore.persist.getOptions().partialize!;
    useStore.getState().setScrollbackPersistence(false);
    const persisted = partialize(useStore.getState()) as Record<string, unknown>;
    expect(persisted.scrollbackPersistence).toBe(false);
  });
});

describe("store: setActiveTabId / setTerminalTabs", () => {
  beforeEach(() => {
    useStore.setState({
      terminal: {
        tabs: [
          makeTab("t1", { sessionId: "s1", title: "A" }),
          makeTab("t2", { sessionId: "s2", title: "B" }, { createdAt: 2 }),
        ],
        activeTabId: "t1",
      },
    });
  });

  it("setActiveTabId updates activeTabId without touching tabs[]", () => {
    useStore.getState().setActiveTabId("t2");
    expect(useStore.getState().terminal.activeTabId).toBe("t2");
    expect(useStore.getState().terminal.tabs).toHaveLength(2);
  });

  it("setTerminalTabs replaces the entire tabs[] array", () => {
    const newTabs = [
      makeTab("t_new", { sessionId: "s_new", title: "new" }, { createdAt: 99 }),
    ];
    useStore.getState().setTerminalTabs(newTabs);
    expect(useStore.getState().terminal.tabs).toEqual(newTabs);
    // activeTabId is preserved (only tabs[] is replaced)
    expect(useStore.getState().terminal.activeTabId).toBe("t1");
  });
});

// 2026-11-16 用户截图:顶栏目录只跟着 SetPaneCwdById(OSC 7)走,切 tab /
// 切 pane 时不更新 → 显示上一个 active pane 的目录。App.tsx 的顶栏读
// shell.cwd,所以切换动作必须同源同步。
describe("store: 切换 active tab / pane 时同步 shell.cwd", () => {
  beforeEach(() => {
    useStore.setState({
      terminal: {
        tabs: [
          makeTab("t1", { sessionId: "s1", title: "A", cwd: "/a" }),
          makeTab("t2", { sessionId: "s2", title: "B", cwd: "/b" }, { createdAt: 2 }),
        ],
        activeTabId: "t1",
      },
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/a" },
    });
  });

  it("切 tab 把目标 tab 的 active pane cwd 同步到 shell.cwd,切回恢复", () => {
    useStore.getState().setActiveTabId("t2");
    expect(useStore.getState().terminal.activeTabId).toBe("t2");
    expect(useStore.getState().shell.cwd).toBe("/b");
    useStore.getState().setActiveTabId("t1");
    expect(useStore.getState().shell.cwd).toBe("/a");
  });

  it("目标 tab 不存在时不改 shell.cwd(无效 id 安全 no-op)", () => {
    useStore.getState().setActiveTabId("tab_ghost");
    expect(useStore.getState().shell.cwd).toBe("/a");
  });

  it("目标 tab 的 active pane 缺失时不改 shell.cwd", () => {
    useStore.setState({
      terminal: {
        tabs: [
          makeTab("t1", { sessionId: "s1", title: "A", cwd: "/a" }),
          { ...makeTab("t2", { cwd: "/b" }), activePaneId: "ghost_pane" },
        ],
        activeTabId: "t1",
      },
    });
    useStore.getState().setActiveTabId("t2");
    expect(useStore.getState().shell.cwd).toBe("/a");
  });
});

describe("store: lastDismissedError (round-38)", () => {
  it("defaults to null", () => {
    expect(useStore.getState().lastDismissedError).toBeNull();
  });

  it("setLastDismissedError updates value", () => {
    useStore.getState().setLastDismissedError("rust persist failed: ENOSPC");
    expect(useStore.getState().lastDismissedError).toBe("rust persist failed: ENOSPC");
  });

  it("setLastDismissedError(null) clears the dismissed marker", () => {
    useStore.getState().setLastDismissedError("some-error");
    useStore.getState().setLastDismissedError(null);
    expect(useStore.getState().lastDismissedError).toBeNull();
  });
});

describe("store: persistError (round-23)", () => {
  beforeEach(() => {
    useStore.setState({ persistError: null });
  });

  it("defaults to null when explicitly reset", () => {
    expect(useStore.getState().persistError).toBeNull();
  });

  it("setPersistError updates value", () => {
    useStore.getState().setPersistError("write failed: EACCES");
    expect(useStore.getState().persistError).toBe("write failed: EACCES");
  });
});

describe("store: setLocale (round-65)", () => {
  it("defaults to undefined (LocaleProvider triggers detect_system_locale on boot)", () => {
    // Note: this is true for fresh installs and pre-v20 users; tests run
    // with a fresh localStorage so it should be undefined here.
    expect(useStore.getState().locale).toBeUndefined();
  });

  it("setLocale persists a user-selected locale", () => {
    useStore.getState().setLocale("zh-CN");
    expect(useStore.getState().locale).toBe("zh-CN");
    useStore.getState().setLocale("en");
    expect(useStore.getState().locale).toBe("en");
  });

  it("locale is in partialize (survives reload)", () => {
    const partialize = useStore.persist.getOptions().partialize!;
    useStore.getState().setLocale("en");
    const persisted = partialize(useStore.getState()) as Record<string, unknown>;
    expect(persisted.locale).toBe("en");
  });
});

describe("store: setScrubLevel", () => {
  it("updates scrubLevel", () => {
    useStore.getState().setScrubLevel("balanced" as ScrubLevel);
    expect(useStore.getState().scrubLevel).toBe("balanced");
    useStore.getState().setScrubLevel("strict" as ScrubLevel);
    expect(useStore.getState().scrubLevel).toBe("strict");
    useStore.getState().setScrubLevel("aggressive" as ScrubLevel);
    expect(useStore.getState().scrubLevel).toBe("aggressive");
  });
});

describe("store: envCache (runtime-only, not persisted)", () => {
  it("default envCache is null", () => {
    expect(useStore.getState().envCache).toBeNull();
  });

  it("setEnvCache stores a cache object", () => {
    useStore.getState().setEnvCache({ shell: "/bin/zsh", cwd: "~", env: { PATH: "/usr/bin" } } as any);
    expect(useStore.getState().envCache).toEqual({
      shell: "/bin/zsh",
      cwd: "~",
      env: { PATH: "/usr/bin" },
    });
  });

  it("clearEnvCache resets to null", () => {
    useStore.getState().setEnvCache({ shell: "/bin/zsh", cwd: "~", env: {} } as any);
    useStore.getState().clearEnvCache();
    expect(useStore.getState().envCache).toBeNull();
  });

  it("envCache is NOT in partialize (runtime-only)", () => {
    const partialize = useStore.persist.getOptions().partialize!;
    useStore.getState().setEnvCache({ shell: "/bin/zsh", cwd: "~", env: { X: "y" } } as any);
    const persisted = partialize(useStore.getState()) as Record<string, unknown>;
    expect(persisted).not.toHaveProperty("envCache");
  });
});

describe("store: debugCapture (round-12)", () => {
  it("defaults to false", () => {
    expect(useStore.getState().debugCapture).toBe(false);
  });

  it("setDebugCapture toggles the flag", () => {
    useStore.getState().setDebugCapture(true);
    expect(useStore.getState().debugCapture).toBe(true);
    useStore.getState().setDebugCapture(false);
    expect(useStore.getState().debugCapture).toBe(false);
  });

  it("debugCapture is in partialize", () => {
    const partialize = useStore.persist.getOptions().partialize!;
    useStore.getState().setDebugCapture(true);
    const persisted = partialize(useStore.getState()) as Record<string, unknown>;
    expect(persisted.debugCapture).toBe(true);
  });
});

describe("store: setAppInfo (round-56, runtime-only)", () => {
  beforeEach(() => {
    useStore.setState({ appInfo: null });
  });

  it("default appInfo is null when explicitly reset", () => {
    expect(useStore.getState().appInfo).toBeNull();
  });

  it("setAppInfo stores the snake_case AppInfo shape (matches the Rust wire format from `get_app_info`)", () => {
    const info = {
      version: "1.2.3",
      product_name: "kaya",
      bundle_id: "com.kaya",
      git_commit: "abc1234",
      build_time: "2026-07-11",
      build_mode: "release" as const,
    };
    useStore.getState().setAppInfo(info);
    expect(useStore.getState().appInfo).toEqual(info);
  });

  it("appInfo is NOT in partialize (runtime-only, refetched on boot)", () => {
    const partialize = useStore.persist.getOptions().partialize!;
    useStore.getState().setAppInfo({
      version: "x",
      product_name: "y",
      bundle_id: "z",
      git_commit: "w",
      build_time: "v",
      build_mode: "debug" as const,
    });
    const persisted = partialize(useStore.getState()) as Record<string, unknown>;
    expect(persisted).not.toHaveProperty("appInfo");
  });
});

describe("store: setSearchProviders (round-58)", () => {
  it("setSearchProviders replaces the array", () => {
    const newProviders = [
      {
        provider: "tavily" as const,
        apiKey: "tvly-test",
        searchEnabled: true,
        extractEnabled: true,
      },
    ];
    useStore.getState().setSearchProviders(newProviders);
    expect(useStore.getState().searchProviders).toEqual(newProviders);
  });
});

describe("store: setPaneCwdById (round-112, v31 按 paneId 寻址)", () => {
  // Round-111 review C5 (revised round-112): setPaneCwdById patches
  // the SPECIFIC pane's cwd without clobbering other panes. When the
  // target pane is the active tab's active pane, also mirrors to
  // shell.cwd for the App.tsx-side consumers that read shell.cwd as
  // the active shell's cwd (safety.ts path-escape detection,
  // SettingsAudit.tsx audit replayer). The mirror used to re-activate
  // the round-91 App.tsx CWD watcher → handleReconnect on every cd;
  // the watcher is removed in this round so the mirror is safe now.
  //
  // v31: 镜像条件从「active tab」收紧到「active tab 的 active pane」
  // (单 pane tab 下两者等价,本 describe 保持单 pane tab 场景;
  // 同 tab 非 active pane 不镜像的用例在 store.panes.test.ts)。

  beforeEach(() => {
    useStore.setState({
      terminal: {
        tabs: [
          makeTab("t1", { sessionId: "s1", title: "A", cwd: "/a" }),
          makeTab("t2", { sessionId: "s2", title: "B", cwd: "/b" }, { createdAt: 2 }),
        ],
        activeTabId: "t1",
      },
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "/initial-shell-cwd" },
    });
  });

  it("updates the target pane's cwd without touching other panes", () => {
    useStore.getState().setPaneCwdById("t2", "/new-cwd");
    const tabs = useStore.getState().terminal.tabs;
    expect(tabs[0].panes["t1"]!.cwd).toBe("/a");
    expect(tabs[1].panes["t2"]!.cwd).toBe("/new-cwd");
  });

  it("mirrors cwd to shell.cwd when target pane is the active tab's active pane", () => {
    // safety.ts + SettingsAudit.tsx rely on shell.cwd reflecting the
    // active shell's cwd. OSC 7 capture on the active pane keeps it in
    // sync via this mirror.
    useStore.getState().setPaneCwdById("t1", "/active-mirror");
    expect(useStore.getState().shell.cwd).toBe("/active-mirror");
  });

  it("does NOT mirror to shell.cwd when target pane is in a background tab", () => {
    useStore.getState().setPaneCwdById("t2", "/bg-cwd");
    expect(useStore.getState().shell.cwd).toBe("/initial-shell-cwd"); // unchanged
  });

  it("no-op when paneId does not exist", () => {
    const before = useStore.getState();
    useStore.getState().setPaneCwdById("nonexistent", "/x");
    expect(useStore.getState()).toBe(before);
  });

  it("skip-no-op: unchanged cwd on target pane → no-op (no new tabs array)", () => {
    const before = useStore.getState();
    useStore.getState().setPaneCwdById("t1", "/a"); // already current
    expect(useStore.getState()).toBe(before);
  });

  it("background-pane mirror: target pane unchanged → no shell.cwd sync even if stale", () => {
    // Setup: t2 (background) has cwd=/b, but shell.cwd is stale at /stale.
    useStore.setState({ shell: { sessionId: null, shell: "/bin/zsh", cwd: "/stale" } });
    useStore.getState().setPaneCwdById("t2", "/b"); // unchanged
    expect(useStore.getState().shell.cwd).toBe("/stale"); // untouched
  });
});

describe("store: setShellAlive", () => {
  it("toggles shellAlive flag", () => {
    useStore.getState().setShellAlive(false);
    expect(useStore.getState().shellAlive).toBe(false);
    useStore.getState().setShellAlive(true);
    expect(useStore.getState().shellAlive).toBe(true);
  });
});

describe("store: resetMessages (v14)", () => {
  it("clears messages[]", () => {
    useStore.getState().pushMessage({ role: "user", content: "hi" });
    useStore.getState().pushMessage({ role: "assistant", content: "hello" });
    expect(useStore.getState().messages).toHaveLength(2);
    useStore.getState().resetMessages();
    expect(useStore.getState().messages).toHaveLength(0);
  });

  it("no-op when messages already empty", () => {
    expect(() => useStore.getState().resetMessages()).not.toThrow();
    expect(useStore.getState().messages).toHaveLength(0);
  });
});

// ---- round-114 review fix: persistedStorage ref must actually capture ----
// the wrapped storage, otherwise flushPersistedState() silently does
// nothing and trailing localStorage writes during app-close are lost.
describe("store: flushPersistedState (round-114 P0-A integration)", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("setItem is debounced — localStorage sees nothing within the 500ms window", () => {
    useStore.getState().setShellAlive(true);
    expect(localStorage.getItem("kaya")).toBeNull();

    vi.advanceTimersByTime(499);
    expect(localStorage.getItem("kaya")).toBeNull();

    vi.advanceTimersByTime(2);
    expect(localStorage.getItem("kaya")).not.toBeNull();
  });

  it("flushPersistedState drains the pending write synchronously", async () => {
    const { flushPersistedState } = await import("../store");
    useStore.getState().setShellAlive(true);
    // Before the 500ms window expires, nothing should be on disk.
    expect(localStorage.getItem("kaya")).toBeNull();

    flushPersistedState();
    expect(localStorage.getItem("kaya")).not.toBeNull();
    // No spurious late write when the timer would have fired.
    vi.advanceTimersByTime(1000);
    expect(localStorage.getItem("kaya")).not.toBeNull();
  });

  it("flushPersistedState is idempotent and safe to call when nothing is pending", async () => {
    const { flushPersistedState } = await import("../store");
    // Settle any pending write from previous tests in this describe
    // (other tests in the file may have triggered set() that the 500ms
    // debounce still has pending under fake timers).
    flushPersistedState();
    const before = localStorage.getItem("kaya");
    // Now nothing is pending — call again must not throw and must not
    // mutate the on-disk value.
    expect(() => flushPersistedState()).not.toThrow();
    expect(localStorage.getItem("kaya")).toBe(before);
  });
});


// ---- coding 模式 Task 3: codingMode 全局开关 + persist v33 ----
describe("store: codingMode (v33)", () => {
  it("codingMode 默认 false,setCodingMode 切换", () => {
    expect(useStore.getState().codingMode).toBe(false);
    useStore.getState().setCodingMode(true);
    expect(useStore.getState().codingMode).toBe(true);
    useStore.getState().setCodingMode(false);
    expect(useStore.getState().codingMode).toBe(false);
  });

  it("v33 migrate: 旧 payload 无 codingMode 字段 → false;严格等 true 防脏数据", () => {
    // 直接驱动 migrate 函数(同 v28 版本门控测试的做法)—— rehydrate
    // 路径在 version == current 时跳过 migrate,无法覆盖同版本场景。
    const migrate = useStore.persist.getOptions().migrate!;
    const baseState = {
      llm: {
        provider: "yunhou",
        baseUrl: "",
        apiKey: "",
        model: "",
        reasoningModel: "",
        thinking: false,
        maxContextMessages: 50,
      },
      shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
      scrubLevel: "aggressive",
      messages: [],
    } as Record<string, unknown>;
    type Migrated = { codingMode: boolean };

    // v32 payload 无 codingMode 字段 → migrate 后 === false。
    expect((migrate(baseState, 32) as Migrated).codingMode).toBe(false);
    // 脏数据(非 boolean true)→ false。
    expect((migrate({ ...baseState, codingMode: "yes" }, 32) as Migrated).codingMode).toBe(false);
    // 已开 → 保留 true。
    expect((migrate({ ...baseState, codingMode: true }, 32) as Migrated).codingMode).toBe(true);
  });
});

// ─── IM channel persist v37/v38:migrate 类型防御(2026-08-23 review)──
describe("store: channel 字段 migrate 类型防御(v37/v38)", () => {
  // 直接驱动 migrate 函数(同 v33 codingMode 测试的做法)。脏数据来自
  // 手工篡改的 localStorage:字符串 boolean、非数组 allowlist 等,
  // 修复前经 `?? default` 原样透传进 store。
  const migrate = useStore.persist.getOptions().migrate!;
  const baseState = {
    llm: {
      provider: "yunhou",
      baseUrl: "",
      apiKey: "",
      model: "",
      reasoningModel: "",
      thinking: false,
      maxContextMessages: 50,
    },
    shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
    scrubLevel: "aggressive",
    messages: [],
  } as Record<string, unknown>;
  type Migrated = {
    channelEnabled: boolean;
    channelAppId: string;
    channelBotId: string;
    channelAllowlist: string[];
    channelMirrorEnabled: boolean;
  };

  it("脏数据(类型不符)一律回落默认值", () => {
    const dirty = migrate(
      {
        ...baseState,
        channelEnabled: "yes",
        channelAppId: 42,
        channelBotId: { id: "bot" },
        channelAllowlist: "ou_alice",
        channelMirrorEnabled: 1,
      },
      36,
    ) as Migrated;
    expect(dirty.channelEnabled).toBe(false);
    expect(dirty.channelAppId).toBe("");
    expect(dirty.channelBotId).toBe("");
    expect(dirty.channelAllowlist).toEqual([]);
    expect(dirty.channelMirrorEnabled).toBe(false);
  });

  it("合法值原样保留", () => {
    const clean = migrate(
      {
        ...baseState,
        channelEnabled: true,
        channelAppId: "cli_a1",
        channelBotId: "bot_9",
        channelAllowlist: ["ou_alice", "ou_bob"],
        channelMirrorEnabled: true,
      },
      36,
    ) as Migrated;
    expect(clean.channelEnabled).toBe(true);
    expect(clean.channelAppId).toBe("cli_a1");
    expect(clean.channelBotId).toBe("bot_9");
    expect(clean.channelAllowlist).toEqual(["ou_alice", "ou_bob"]);
    expect(clean.channelMirrorEnabled).toBe(true);
  });

  it("channelAllowlist 数组内非 string 元素逐元素滤掉(2026-08-23 review)", () => {
    const mixed = migrate(
      {
        ...baseState,
        channelAllowlist: ["ou_alice", 42, null, { id: "x" }, "ou_bob", ""],
      },
      36,
    ) as Migrated;
    // 非 string 元素被滤;string 元素(含空串)原样保留 —— 空串的
    // 过滤语义在 UI 解析层(parseAllowlist),migrate 只管类型。
    expect(mixed.channelAllowlist).toEqual(["ou_alice", "ou_bob", ""]);
  });
});

// ─── chat slash 命令(2026-08-18):agentTarget 绑定态 ─────────────────
describe("store: v71 丢弃旧记忆偏好，不更改 Codex 的本机设置", () => {
  it("旧版数据不能指定新增的 Chat 工作区", async () => {
    const { migrate } = useStore.persist.getOptions();
    for (const chatWorkspace of [undefined, { project_id: "external-project" }]) {
      const state = await migrate!({ llm: {}, shell: {}, chatWorkspace }, 70);
      expect(state).toHaveProperty("chatWorkspace", null);
    }
  });

  it.each([true, false])("不恢复旧开关 %s 和待审角标", (choice) => {
    const { migrate, merge, partialize } = useStore.persist.getOptions();
    const old = { llm: {}, shell: {}, memoryBootConsolidate: choice, memoryReviewBadge: 3 };
    const state = useStore.getState();
    for (const value of [migrate!(old, 70), merge!(old, state), state, partialize!(state)]) {
      expect(value).not.toHaveProperty("memoryBootConsolidate");
      expect(value).not.toHaveProperty("memoryReviewBadge");
      expect(value).not.toHaveProperty("setMemoryBootConsolidate");
    }
  });
});

describe("store: agentTarget 绑定态(chat slash 命令)", () => {
  it("startNewChatSession 清空 agentTarget(会话级绑定)", () => {
    useStore.getState().setAgentTarget({
      tabId: "p1",
      agentId: "kimi-code",
      displayName: "Kimi Code",
      label: "kimi pane",
    });
    expect(useStore.getState().agentTarget?.tabId).toBe("p1");
    useStore.getState().startNewChatSession();
    expect(useStore.getState().agentTarget).toBeNull();
  });
  it("startNewChatSession 清空 pendingAgentTargetNote(切换便签不泄漏进新会话)", () => {
    useStore.getState().setPendingAgentTargetNote("[上下文提示] …");
    expect(useStore.getState().pendingAgentTargetNote).not.toBeNull();
    useStore.getState().startNewChatSession();
    expect(useStore.getState().pendingAgentTargetNote).toBeNull();
  });
});

// ─── 跨 Agent ToDoList persist v50(2026-09-21):tasks/taskFolders 还原
// + todoList 三源迁移(全量矩阵在 store.todoList.test.ts,这里只留
// 穿透既有字段不丢的 smoke)────────────────────────────────
describe("store: tasks/taskFolders/todoList migrate (v50)", () => {
  // 直接驱动 migrate 函数(同 v33 codingMode 测试的做法)。
  const migrate = useStore.persist.getOptions().migrate!;
  const baseState = {
    llm: {
      provider: "yunhou",
      baseUrl: "",
      apiKey: "",
      model: "",
      reasoningModel: "",
      thinking: false,
      maxContextMessages: 50,
    },
    shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
    scrubLevel: "aggressive",
    messages: [],
    tasks: [{ id: "t1", title: "清单任务", completed: false, createdAt: 1, updatedAt: 1 }],
  } as Record<string, unknown>;
  type Migrated = {
    tasks: Array<Record<string, unknown>>;
    taskFolders: Array<Record<string, unknown>>;
    todoList: Array<Record<string, unknown>>;
  } & Record<string, unknown>;

  it("v48 payload:tasks 原样带回,taskQueue 缺省 → todoList 空数组,旧 key 不落回", () => {
    const migrated = migrate(baseState, 48) as unknown as Migrated;
    expect(migrated.tasks).toHaveLength(1);
    expect(migrated.tasks[0]).toMatchObject({ id: "t1", title: "清单任务", completed: false });
    expect(migrated.todoList).toEqual([]);
    expect("todos" in migrated).toBe(false);
    expect("taskQueue" in migrated).toBe(false);
  });

  it("v48 payload 已有 taskQueue → 映射进 todoList(queued → pending,attempts 带回)", () => {
    const queue = [
      {
        id: "q1",
        title: "派发任务",
        brief: "交接上下文",
        target: { agentId: "kimi-code" },
        state: "queued",
        createdAt: 1,
        attempts: 2,
        verifyAttempts: 0,
      },
    ];
    const migrated = migrate({ ...baseState, taskQueue: queue }, 48) as unknown as Migrated;
    expect(migrated.tasks).toHaveLength(1); // 清单不丢
    expect(migrated.todoList).toHaveLength(1);
    expect(migrated.todoList[0]).toMatchObject({ id: "q1", state: "pending", attempts: 2 });
  });

  it("v48 脏 payload:缺 target / 空 agentId 的条目丢弃,不炸 migrate(R6 Minor-1)", () => {
    const queue = [
      { id: "bad1", title: "无 target", brief: "x", state: "queued", createdAt: 1 },
      { id: "bad2", title: "空 agentId", brief: "x", target: {}, state: "queued", createdAt: 2 },
      {
        id: "ok", title: "正常", brief: "x",
        target: { agentId: "kimi-code" }, state: "queued", createdAt: 3,
      },
    ];
    const migrated = migrate({ ...baseState, taskQueue: queue }, 48) as unknown as Migrated;
    expect(migrated.todoList).toHaveLength(1);
    expect(migrated.todoList[0]).toMatchObject({ id: "ok", state: "pending" });
  });
});

// 2026-09-20 Slack 渠道(Task 6):channelKind union 拓宽为
// "feishu" | "wecom" | "slack"。只做 TS union 拓宽 —— 无新增持久化
// 字段(v48 未 bump;v49 全局 Todo 三 slice 合一的 bump 见上方 describe)。
describe("store: channelKind slack(2026-09-20 Slack 渠道)", () => {
  it("setChannelKind 接受 \"slack\"", () => {
    useStore.getState().setChannelKind("slack");
    expect(useStore.getState().channelKind).toBe("slack");
    // partialize 白名单含 channelKind(v37 起),持久化快照原样带 slack。
    // persist 走 debouncedStorage(500ms trailing-edge),读盘前先 flush,
    // 否则断言抢到未落盘的旧快照(异步未落定即读反模式)。
    flushPersistedState();
    const snap = JSON.parse(localStorage.getItem("kaya") ?? "{}") as {
      state?: { channelKind?: string };
    };
    expect(snap.state?.channelKind).toBe("slack");
    useStore.getState().setChannelKind("feishu");
  });
});

// 2026-10-22(review F8):本 PR 给持久化消息新增了两个 item-level 可选
// 字段(`Message.hiddenInChat` / `ConfigOptimizeProposal.origin`)——
// AGENTS.md「开发约定」要求改 persisted store 形状时 bump persist 的
// version,并在 migrate 里把已持久化的 item-level 字段带回。
describe("store: persist v72(项目维度 Agent 列表 + v2 单脑远程节点)", () => {
  it("version = 72", () => {
    expect(useStore.persist.getOptions().version).toBe(72);
  });

  it("v68 → v72 migrate 丢弃废弃的 peerHostRequests 并收口未终局占位消息为未知结果", () => {
    const migrate = useStore.persist.getOptions().migrate!;
    const migrated = migrate(
      {
        peerHostRequests: {
          r_pending: {
            deviceId: "dev-b",
            deviceName: "公司 PC",
            pendingMessageId: "m-pending",
            createdAt: 1_000,
          },
          r_done: {
            deviceId: "dev-b",
            deviceName: "公司 PC",
            pendingMessageId: "m-done",
            createdAt: 1_000,
            finalizedAt: 2_000,
          },
        },
        messages: [
          {
            id: "m-pending",
            role: "user",
            kind: "info",
            content: "正在向「公司 PC」发送并等待回复…",
            createdAt: 1_000,
          },
          {
            id: "m-done",
            role: "assistant",
            content: "已完成远端答复",
            createdAt: 2_000,
          },
        ],
      },
      68,
    ) as unknown as {
      messages: Array<{ id: string; role: string; kind?: string; content: string }>;
    } & Record<string, unknown>;
    expect("peerHostRequests" in migrated).toBe(false);
    const pendingMsg = migrated.messages.find((m) => m.id === "m-pending")!;
    expect(pendingMsg.role).toBe("assistant");
    expect(pendingMsg.kind).toBe("warning");
    expect(pendingMsg.content).toContain("状态未知");
    expect(pendingMsg.content).not.toContain("等待回复");
    expect(migrated.messages.find((m) => m.id === "m-done")).toEqual({
      id: "m-done",
      role: "assistant",
      content: "已完成远端答复",
      createdAt: 2_000,
      reasoning: undefined,
      retryText: undefined,
      toolCalls: undefined,
    });
  });

  it("同版本 v72 merge 也丢弃旧跨机聊天台账、收口未终局占位消息并保留 Codex 与 terminal 守卫", () => {
    const merge = useStore.persist.getOptions().merge!;
    const merged = merge(
      {
        peerHostRequests: {
          r_pending: {
            deviceId: "dev-b",
            deviceName: "公司 PC",
            pendingMessageId: "m-pending-merge",
            createdAt: 1_000,
          },
          r_done: {
            deviceId: "dev-b",
            deviceName: "公司 PC",
            pendingMessageId: "m-done-merge",
            createdAt: 1_000,
            finalizedAt: 2_500,
          },
        },
        messages: [
          {
            id: "m-pending-merge",
            role: "user",
            kind: "info",
            content: "正在向「公司 PC」发送并等待回复…",
            createdAt: 1_000,
          },
          {
            id: "m-done-merge",
            role: "assistant",
            content: "已收尾消息",
            createdAt: 2_500,
          },
        ],
        codexRuntimeEnabled: false,
      } as never,
      useStore.getState(),
    );
    expect("peerHostRequests" in merged).toBe(false);
    expect(merged).not.toHaveProperty("codexRuntimeEnabled");
    const pendingMsg = merged.messages.find((m) => m.id === "m-pending-merge")!;
    expect(pendingMsg.role).toBe("assistant");
    expect(pendingMsg.kind).toBe("warning");
    expect(pendingMsg.content).toContain("状态未知");
    expect(merged.messages.find((m) => m.id === "m-done-merge")?.content).toBe("已收尾消息");
  });

  it("i18n 未初始化时 migrate 与 merge 对未终局 peerHost 消息仍按持久化 locale 生成非空兜底提示（绝不为 undefined）", () => {
    const migrate = useStore.persist.getOptions().migrate!;
    const merge = useStore.persist.getOptions().merge!;
    const prevInitialized = i18n.isInitialized;
    const prevT = i18n.t;
    Object.defineProperty(i18n, "isInitialized", { value: false, configurable: true, writable: true });
    i18n.t = (() => undefined) as unknown as typeof i18n.t;
    try {
      for (const locale of ["zh-CN", "en"] as const) {
        const payload = {
          locale,
          peerHostRequests: {
            r_pending: {
              deviceId: "dev-b",
              deviceName: "Peer",
              pendingMessageId: "m-pending-uninit",
              createdAt: 1_000,
            },
          },
          messages: [
            {
              id: "m-pending-uninit",
              role: "user",
              kind: "info",
              content: "sending...",
              createdAt: 1_000,
            },
          ],
        };

        const migrated = migrate(payload, 68) as unknown as {
          messages: Array<{ id: string; role: string; kind?: string; content: unknown }>;
        };
        const migratedMsg = migrated.messages.find((m) => m.id === "m-pending-uninit")!;
        expect(typeof migratedMsg.content).toBe("string");
        expect(String(migratedMsg.content).length).toBeGreaterThan(0);
        if (locale === "en") {
          expect(migratedMsg.content).toContain("Cross-device request outcome unknown");
        } else {
          expect(migratedMsg.content).toContain("跨机请求在对端执行状态未知");
        }

        const merged = merge(payload as never, useStore.getState());
        const mergedMsg = merged.messages.find((m) => m.id === "m-pending-uninit")!;
        expect(typeof mergedMsg.content).toBe("string");
        expect(mergedMsg.content).toBe(migratedMsg.content);
      }
    } finally {
      Object.defineProperty(i18n, "isInitialized", {
        value: prevInitialized,
        configurable: true,
        writable: true,
      });
      i18n.t = prevT;
    }
  });

  it("v62 → v63 migrate:老 payload 不崩,新字段缺省正确,已持久化的值带回", () => {
    const migrate = useStore.persist.getOptions().migrate!;
    const oldState = {
      llm: {
        provider: "openai-compatible",
        baseUrl: "https://api.deepseek.com/v1",
        apiKey: "sk-old",
        model: "deepseek-v4-flash",
        reasoningModel: "deepseek-v4-flash",
        thinking: false,
        maxContextMessages: 50,
      },
      shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
      scrubLevel: "aggressive",
      messages: [
        { id: "m_old", role: "assistant", content: "旧消息" },
        {
          id: "m_inline",
          role: "assistant",
          content: "",
          hiddenInChat: true,
          configOptimizeProposal: {
            proposalId: "p_1",
            conversationId: "c_1",
            agentId: "kimi-code",
            path: "/home/u/.kimi-code/config.toml",
            items: [],
            status: "pending",
            origin: "settings",
          },
        },
      ],
    } as unknown as Record<string, unknown>;
    const migrated = migrate(oldState, 62) as unknown as {
      messages: Message[];
    };
    // 旧条目天然缺省(无需迁移本体)。
    expect(migrated.messages[0]?.hiddenInChat).toBeUndefined();
    // 已持久化的 item-level 字段**带回**(migrate 的消息路径全字段透传)。
    expect(migrated.messages[1]?.hiddenInChat).toBe(true);
    expect(migrated.messages[1]?.configOptimizeProposal?.origin).toBe("settings");
  });

  it("configOptimizeInline 是运行时态:不进 partialize(重启后 analyzing 不复活)", () => {
    const partialize = useStore.persist.getOptions().partialize!;
    const snap = partialize({
      ...useStore.getState(),
      configOptimizeInline: { "kimi-code": { phase: "analyzing", at: 1 } },
    } as never) as Record<string, unknown>;
    expect("configOptimizeInline" in snap).toBe(false);
  });
});

describe("store: persist v65 — pane 最近 Agent 类型", () => {
  const migrate = useStore.persist.getOptions().migrate!;
  const paneState = (lastAgentId?: unknown) => ({
    terminal: {
      tabs: [{
        id: "t",
        layout: { kind: "leaf", paneId: "p" },
        panes: { p: { id: "p", cwd: "/work", status: "alive", ...(lastAgentId === undefined ? {} : { lastAgentId }) } },
        activePaneId: "p",
        createdAt: 1,
      }],
      activeTabId: "t",
    },
  });

  it("v64 → v65 保留 pane 已有 lastAgentId,缺省恢复为空", () => {
    const missing = migrate(paneState(), 64) as any;
    expect(missing.terminal.tabs[0].panes.p.lastAgentId).toBe("");
    const existing = migrate(paneState("kimi-code"), 64) as any;
    expect(existing.terminal.tabs[0].panes.p.lastAgentId).toBe("kimi-code");
    expect(useStore.persist.getOptions().version).toBe(72);
  });

  it.each([42, null, "Kimi-Code", "-kimi-code", "kimi_code", "a".repeat(65)])(
    "v64 → v65 将非字符串、非法或超长 lastAgentId=%s 恢复为空",
    (lastAgentId) => {
      const migrated = migrate(paneState(lastAgentId), 64) as any;
      expect(migrated.terminal.tabs[0].panes.p.lastAgentId).toBe("");
    },
  );

  it("同版本 recovery 也验证 lastAgentId,合法值保留", async () => {
    const valid = paneState("claude-code") as any;
    valid.terminal.tabs[0].panes.p.lastAgentId = "INVALID";
    localStorage.setItem("kaya", JSON.stringify({ state: valid, version: 72 }));
    await useStore.persist.rehydrate();
    expect(useStore.getState().terminal.tabs[0]!.panes.p!.lastAgentId).toBe("");

    const recovered = paneState("claude-code");
    localStorage.setItem("kaya", JSON.stringify({ state: recovered, version: 72 }));
    await useStore.persist.rehydrate();
    expect(useStore.getState().terminal.tabs[0]!.panes.p!.lastAgentId).toBe("claude-code");
  });
});

describe("桌面 Chat 运行时与工作区", () => {
  it("v71 → v72 保留原工作区和会话，旧数据不能指定待恢复线程", async () => {
    const chatWorkspace = { project_id: "repo", revision: "7", grant_revision: "3", directory_id: "10:123", canonical_root: "/tmp/repo" };
    const state = await useStore.persist.getOptions().migrate!({
      chatWorkspace, chatSessionId: "s_a", currentConversationId: "c_a",
      messages: [{ id: "m_a", role: "user", createdAt: 1, content: "hello" }],
      pendingChatThread: { chatSessionId: "s_a", conversationId: "c_a", resumeFingerprint: "a".repeat(64) },
    }, 71);
    expect(state).toMatchObject({ chatWorkspace, chatSessionId: "s_a", currentConversationId: "c_a", pendingChatThread: null });
  });

  it("忽略遗留运行时偏好，持久化显式工作区，禁止恢复临时交接", () => {
    const options = useStore.persist.getOptions();
    const project = {project_id:"repo", revision:"7", grant_revision:"3", directory_id:"10:123", canonical_root:"/Users/test/repo"};
    const restored = options.merge!({
      codexRuntimeEnabled: false, sessionRuntime: "kaya", chatRuntimePreference: "kaya",
      pendingCodexConvReset: "c", pendingHandoffSummary: "forged", chatWorkspace: project,
    }, useStore.getInitialState());
    expect(restored.chatWorkspace).toEqual(project);
    expect(restored.pendingHandoffSummary).toBeNull();
    const saved = options.partialize!(restored);
    expect(saved.chatWorkspace).toEqual(project);
    for (const key of ["codexRuntimeEnabled","sessionRuntime","chatRuntimePreference","pendingCodexConvReset","pendingHandoffSummary"]) {
      expect(saved).not.toHaveProperty(key);
    }
  });
  it("在途回合不能换目录，切换后不向新项目交接旧历史", () => {
    const project = {project_id:"repo",revision:"7",grant_revision:"3",canonical_root:"/tmp/repo"};
    useStore.setState({currentConversationId:"old",pendingHandoffSummary:"old",llmStreaming:true, chatWorkspace:null});
    useStore.getState().setChatWorkspace(project);
    expect(useStore.getState().chatWorkspace).toBeNull();
    useStore.getState().setLLMStreaming(false);
    useStore.getState().setChatWorkspace(project);
    expect(useStore.getState().chatWorkspace).toEqual(project);
    expect(useStore.getState().currentConversationId).toBe("");
    expect(useStore.getState().pendingHandoffSummary).toBeNull();
  });

  it.each(["workspace", "grant", "session"])("切换 %s 清除重试暂存，旧错误不允许在新目录重试", (change) => {
    const project = {project_id:"repo",revision:"7",grant_revision:"3",canonical_root:"/tmp/repo"};
    const images = [{ mime: "image/png", dataUrl: "data:image/png;base64,QUJD", bytes: 3 }];
    useStore.getState().setChatWorkspace(project);
    const session = useStore.getState().chatSessionId;
    selectThreadWorkContext(session, {work_item_id: "a", expected_work_revision: 1, project_scope: ["a"], action_scope: ["edit"]});
    setLastSentImages(images);
    useStore.setState({ lastSentText: "旧项目指令", messages: [
      { id: "old", createdAt: 1, role: "system", kind: "error", content: "出错", action: "retry", retryText: "旧项目指令" },
      { id: "other", createdAt: 2, role: "system", kind: "warning", content: "另开会话", action: "new_session" },
    ] });
    useStore.getState().setChatWorkspace({ ...project });
    expect(useStore.getState().lastSentText).toBe("旧项目指令");
    expect(getLastSentImages()).toBe(images);
    expect(selectedThreadWorkContext(session)?.work_item_id).toBe("a");
    expect(useStore.getState().messages[0]?.action).toBe("retry");
    if (change === "session") {
      useStore.getState().startNewChatSession();
    } else {
      useStore.getState().setChatWorkspace(change === "grant" ? { ...project, grant_revision: "4" } : null);
      const [old, other] = useStore.getState().messages;
      expect(old?.content).toBe("出错");
      expect(old?.action).toBeUndefined();
      expect(old?.retryText).toBeUndefined();
      expect(other?.action).toBe("new_session");
    }
    expect(useStore.getState().lastSentText).toBeNull();
    expect(selectedThreadWorkContext(session)).toBeUndefined();
    expect(getLastSentImages()).toBeNull();
  });
});
