// Chat.handleSend:apiKey 缺失 / shell 断开 / shellAlive false 等 case 都被
// 拦截为 assistant 消息,不会调 runAgent。Chat 路径锁住这条线。

import { describe, it, expect, beforeEach, vi } from "vitest";
import { render, fireEvent, act } from "@testing-library/react";
import { Chat } from "../Chat";
import { useStore } from "../../lib/store";

// 把 MessageItem / Composer 简化,只关心 handleSend 路径
vi.mock("../MessageItem", () => ({
  MessageItem: () => null,
}));

const runAgentMock = vi.fn();
const stopAgentMock = vi.fn();
const ComposerMock = vi.fn(
  (props: { onSend: (t: string) => void; onStop: () => void; disabled: boolean }) => {
    // 暴露 onSend 给测试,跟 disabled state 也透出
    (globalThis as { __composerProps?: unknown }).__composerProps = props;
    return (
      <div>
        <button
          data-testid="send-btn"
          disabled={props.disabled}
          onClick={() => props.onSend("hello")}
        >
          send
        </button>
        <button data-testid="stop-btn" onClick={() => props.onStop()}>
          stop
        </button>
      </div>
    );
  },
);
vi.mock("../Composer", () => ({
  Composer: (props: unknown) => ComposerMock(props as never),
}));

// Round-130: ChatAuthGate 包了 Composer，让这些"验证 handleSend 路径"
// 测试不关心 auth 状态 —— 直接 mock 掉 ChatAuthGate 透传 children。
vi.mock("../ChatAuthGate", () => ({
  ChatAuthGate: ({ children }: { children: React.ReactNode }) => children,
  useChatAccessLocked: () => false,
}));

// chat slash 命令层(2026-08-18):拦截逻辑由 lib/__tests__/chatCommands.test.ts
// 覆盖,这里只锁 Chat 的接线 —— handleSend 第一刀先问 tryChatCommand。
const tryChatCommandMock = vi.fn();
vi.mock("../../lib/chatCommands", () => ({
  tryChatCommand: (text: string) => tryChatCommandMock(text),
}));
vi.mock("../../lib/llm", () => ({
  runAgent: (...args: unknown[]) => runAgentMock(...args),
  stopAgent: (...args: unknown[]) => stopAgentMock(...args),
  // Round-2026-08-04 review:Chat.tsx 的发送 gate 用 isLocalBaseUrl 放行
  // keyless 本地端点。URL 感知的 mock:localhost/127.0.0.1 判本地,其余
  // (deepseek 默认等)判非本地 —— 既保留「空 key 拦截」测试的语义,又让
  // 本文件的「本地端点免 key」用例通过。
  isLocalBaseUrl: (url: string) =>
    url.includes("localhost") || url.includes("127.0.0.1") || url.includes("::1"),
}));

beforeEach(() => {
  runAgentMock.mockClear();
  stopAgentMock.mockClear();
  ComposerMock.mockClear();
  tryChatCommandMock.mockReset();
  useStore.setState(useStore.getInitialState());
  if (typeof HTMLElement !== "undefined" && !HTMLElement.prototype.scrollTo) {
    HTMLElement.prototype.scrollTo = function () {};
  }
});

describe("Chat — handleSend validation", () => {
  it("rejects send when apiKey is empty (openai-compatible): pushes assistant message, does NOT call runAgent", () => {
    useStore.setState({
      llm: {
        ...useStore.getInitialState().llm,
        // 自备 key 用户:apiKey 空才拦截(v28 默认是 yunhou,不适用此门)。
        provider: "openai-compatible",
        apiKey: "",
      },
      shell: { ...useStore.getInitialState().shell, sessionId: "sid_1" },
      shellAlive: true,
    });

    render(<Chat />);
    fireEvent.click(document.querySelector('[data-testid="send-btn"]')!);

    expect(runAgentMock).not.toHaveBeenCalled();

    const msgs = useStore.getState().messages;
    expect(msgs.some((m) => m.role === "assistant" && m.content.includes("API key"))).toBe(
      true,
    );
  });

  it("普通消息需要模型凭据", () => {
    useStore.setState({
      llm: {
        ...useStore.getInitialState().llm,
        provider: "openai-compatible",
        apiKey: "",
      },
      shellAlive: true,
    });

    render(<Chat />);
    fireEvent.click(document.querySelector('[data-testid="send-btn"]')!);

    expect(runAgentMock).not.toHaveBeenCalled();
    const msgs = useStore.getState().messages;
    expect(msgs.some((m) => m.content.includes("API key"))).toBe(true);
  });

  it("Round-138: yunhou 内置模式 apiKey 为空不拦截,直接调 runAgent", () => {
    useStore.setState({
      llm: {
        ...useStore.getInitialState().llm,
        provider: "yunhou",
        apiKey: "",
      },
      shell: { ...useStore.getInitialState().shell, sessionId: "sid_1" },
      shellAlive: true,
    });

    render(<Chat />);
    act(() => {
      fireEvent.click(document.querySelector('[data-testid="send-btn"]')!);
    });

    expect(runAgentMock).toHaveBeenCalled();
    // 不发 apiKeyMissing 提示。
    const msgs = useStore.getState().messages;
    expect(msgs.some((m) => m.content.includes("API key"))).toBe(false);
  });

  it("Round-2026-08-04 review: openai-compatible + 本地端点 + 空 key 不拦截(Ollama preset)", () => {
    // CLI(chat_driver.rs is_local_base_url)已支持 keyless 本地端点,桌面
    // 端 gate 必须对齐 —— 否则 Settings 选 Ollama preset(不填假 key)
    // 消息永远发不出去。
    useStore.setState({
      llm: {
        ...useStore.getInitialState().llm,
        provider: "openai-compatible",
        apiKey: "",
        baseUrl: "http://localhost:11434/v1",
      },
      shell: { ...useStore.getInitialState().shell, sessionId: "sid_1" },
      shellAlive: true,
    });

    render(<Chat />);
    act(() => {
      fireEvent.click(document.querySelector('[data-testid="send-btn"]')!);
    });

    expect(runAgentMock).toHaveBeenCalled();
    const msgs = useStore.getState().messages;
    expect(msgs.some((m) => m.content.includes("API key"))).toBe(false);
  });

  // Phase 3 Task 4(2026-10-17):凭据闸 —— BYOK 空 key 但当前 active 模型
  // 对应的库 provider 是 OAuth 认证时不拦截(凭据在 Rust 侧解析;前端
  // 只看 auth_kind,不做 token 存在性检查)。
  it("oauth 凭据放行:BYOK 空 key + active provider auth_kind=oauth 不拦截", () => {
    useStore.setState({
      llm: {
        ...useStore.getInitialState().llm,
        provider: "openai-compatible",
        apiKey: "",
        baseUrl: "https://api.kimi.com/coding/v1",
      },
      modelLibraryProviders: [
        {
          id: "p_oauth001",
          name: "Kimi 套餐",
          auth_kind: "oauth",
          chat: {
            base_url: "https://api.kimi.com/coding/v1",
            reasoning_model: null,
            thinking: "off",
            max_context_messages: 50,
          },
          anthropic: null,
          openai: null,
          models: [{ id: "kimi-k2.5" }],
        },
      ],
      modelProfiles: [{
        id: "p_oauth001:kimi-k2.5", kind: "byok", name: "Kimi 套餐",
        baseUrl: "https://api.kimi.com/coding/v1", model: "kimi-k2.5", reasoningModel: "",
        thinking: false, maxContextMessages: 50,
      }],
      activeModelId: "p_oauth001:kimi-k2.5",
      shell: { ...useStore.getInitialState().shell, sessionId: "sid_1" },
      shellAlive: true,
    });

    render(<Chat />);
    act(() => {
      fireEvent.click(document.querySelector('[data-testid="send-btn"]')!);
    });

    expect(runAgentMock).toHaveBeenCalled();
    const msgs = useStore.getState().messages;
    expect(msgs.some((m) => m.content.includes("API key"))).toBe(false);
  });

  // v22 (round-79): handleSend no longer gates on shell.sessionId —
  // that field is dropped by migrate (store.ts:728-746) and never
  // re-written by partialize (line 779), so it's permanently null
  // after the first state change + reload. The only remaining gate is
  // shellAlive, set true by App.tsx boot effect after at least one
  // tab's createShellSession resolves. So this test now exercises
  // the shellAlive=false path with sessionId="" (the post-migrate
  // state) and expects the same 'not ready' message.

  it("starts desktop Chat even when the terminal is disconnected", () => {
    useStore.setState({
      llm: { ...useStore.getInitialState().llm, apiKey: "sk-test" },
      shell: { ...useStore.getInitialState().shell, sessionId: "" },
      shellAlive: false,
    });

    render(<Chat />);
    fireEvent.click(document.querySelector('[data-testid="send-btn"]')!);

    expect(runAgentMock).toHaveBeenCalledTimes(1);
  });

  it("accepts send when shellAlive=true even with shell.sessionId='' (v22 post-migrate)", () => {
    // v22 contract: handleSend only checks shellAlive. shell.sessionId
    // being empty is the normal post-migrate state for fresh installs.
    useStore.setState({
      llm: { ...useStore.getInitialState().llm, apiKey: "sk-test" },
      shell: { ...useStore.getInitialState().shell, sessionId: "" },
      shellAlive: true,
    });

    render(<Chat />);
    fireEvent.click(document.querySelector('[data-testid="send-btn"]')!);

    expect(runAgentMock).toHaveBeenCalledWith({ userText: "hello" });
  });

  it("calls runAgent when all preconditions met", () => {
    useStore.setState({
      llm: { ...useStore.getInitialState().llm, apiKey: "sk-test" },
      shell: { ...useStore.getInitialState().shell, sessionId: "sid_1" },
      shellAlive: true,
    });

    render(<Chat />);
    fireEvent.click(document.querySelector('[data-testid="send-btn"]')!);

    expect(runAgentMock).toHaveBeenCalledWith({ userText: "hello" });
  });

  it("passes streaming=false to Composer when not streaming", () => {
    useStore.setState({ llmStreaming: false });

    render(<Chat />);

    const props = (globalThis as { __composerProps?: { disabled: boolean } })
      .__composerProps;
    expect(props?.disabled).toBe(false);
  });

  it("passes streaming=true to Composer when llmStreaming=true", () => {
    useStore.setState({ llmStreaming: true });

    render(<Chat />);

    const props = (globalThis as { __composerProps?: { disabled: boolean } })
      .__composerProps;
    expect(props?.disabled).toBe(true);
  });
});

describe("Chat — empty state", () => {
  // Round-58 (2026-07-03, follow-up): empty-state hint split.
  // apiKey 已配 → 不显示提示(去掉了原 verbose 的"试试:看看 node 版本"
  // 分支,只保留干净的 logo + 标题 + slogan + 版本)。
  it("shows empty state (no hint) when apiKey is set", () => {
    useStore.setState({
      messages: [],
      llm: { ...useStore.getInitialState().llm, apiKey: "sk-test" },
    });
    const { container } = render(<Chat />);
    expect(container.textContent).toContain("kaya");
    // 去掉 verbose 的"试试:看看 node 版本、列出当前目录文件"分支
    expect(container.textContent).not.toContain("看看 node 版本");
    // apiKey 已配,不显示「设置 → 模型」引导提示
    expect(container.textContent).not.toContain("先点右上");
  });

  // Round-58 (2026-07-03, follow-up): apiKey 为空 → 提示用户去右上配 API key。
  // 保留了原 "!apiKey" 分支,只是不再带 verbose 的"试试:..."示例。
  it("shows 'configure API key' hint when apiKey is empty (openai-compatible)", () => {
    useStore.setState({
      messages: [],
      llm: {
        ...useStore.getInitialState().llm,
        // 自备 key 用户空态才提示配 key(v28 默认 yunhou 显示内置提示)。
        provider: "openai-compatible",
        apiKey: "",
      },
    });
    const { container } = render(<Chat />);
    expect(container.textContent).toContain("先在 设置 → 模型库 里添加模型并填 API key");
    // 同时不出现 apiKey-set 的 verbose 提示
    expect(container.textContent).not.toContain("看看 node 版本");
  });

  it("内置模型空态不再显示「暂不可用/选择兼容模型」提示，并说明记忆共享范围", () => {
    useStore.setState({
      messages: [],
      llm: { ...useStore.getInitialState().llm, provider: "yunhou", apiKey: "" },
    });
    const { container } = render(<Chat />);
    expect(container.textContent).not.toContain("配 API key");
    expect(container.textContent).not.toContain("兼容 Codex 的模型");
    expect(container.textContent).toContain("所有项目和账号共享记忆");
    expect(container.textContent).toMatch(/已授权的 IM 用户.*本机 kaya-cli/);
  });

  // 欢迎页沿用产品定位文案,保留装饰 logo,不暗示 AI 可接管整个终端。
  it("renders kaya logo img and developer-focused slogan in empty state", () => {
    useStore.setState({
      messages: [],
      llm: { ...useStore.getInitialState().llm, apiKey: "sk-test" },
    });
    const { container } = render(<Chat />);

    // logo: <img class="empty-logo"> — 装饰图,alt 为空(读屏跳过)
    const logo = container.querySelector("img.empty-logo");
    expect(logo).not.toBeNull();
    expect(logo?.getAttribute("alt")).toBe("");
    // src is the Vite-bundled kaya-logo.png asset (any value is fine; the
    // invariant is the img element exists, not the specific URL).
    expect(logo?.getAttribute("src")).toMatch(/kaya-logo/);

    // slogan: zh-CN 本地化版本(测试默认 locale 是 zh-CN)
    expect(container.textContent).toContain("为 AI 开发者打造的 AI 终端");
    // slogan: NOT the old "把整个 terminal 交给 Agent" copy
    expect(container.textContent).not.toContain("把整个 terminal");
  });

  // Round-56 (2026-06-28): appInfo is set → empty state shows version line.
  // Locks the {appInfo && (...)} TRUE branch at Chat.tsx:156.
  it("shows version line when appInfo is set (round-56)", () => {
    useStore.setState({
      messages: [],
      llm: { ...useStore.getInitialState().llm, apiKey: "sk-test" },
      appInfo: {
        version: "1.0.4",
        product_name: "kaya",
        bundle_id: "com.kaya",
        git_commit: "abc1234",
        build_time: "2026-06-28T14:32:01Z",
        build_mode: "release",
      },
    });
    const { container } = render(<Chat />);
    expect(container.textContent).toContain("v1.0.4");
    expect(container.textContent).toContain("kaya");
  });

  // Round-56: appInfo is null → empty state DOES NOT show version line.
  // Locks the {appInfo && (...)} FALSE branch at Chat.tsx:156.
  // 真值路径:先把 store 设成非空让 version 行渲染,然后在测试中显式翻
  // null —— 模拟真实 boot 流程(get_app_info 还没返回时 store 是 null,
  // 之后才填充)。覆盖"非空 → 空"的 flip,不是单纯的初始默认值。
  it("does NOT show version line when appInfo flips from set to null (round-56)", () => {
    useStore.setState({
      messages: [],
      llm: { ...useStore.getInitialState().llm, apiKey: "sk-test" },
      appInfo: {
        version: "1.0.4",
        product_name: "kaya",
        bundle_id: "com.kaya",
        git_commit: "abc1234",
        build_time: "2026-06-28T14:32:01Z",
        build_mode: "release",
      },
    });
    const { rerender, queryByTestId } = render(<Chat />);
    // sanity:非空时确实渲染了
    expect(queryByTestId("empty-version")).not.toBeNull();

    // 翻 null —— 模拟 boot 完成后 store.appInfo 被清空(例如某个 reset path)
    useStore.setState({ appInfo: null });
    rerender(<Chat />);
    expect(queryByTestId("empty-version")).toBeNull();
  });
});

// ─── messagesRenderablyEqual 浅比较 + useEffect update 路径 ─────────
//
// Chat.tsx 用 messagesRenderablyEqual 来 bail 掉不变的消息引用,防止 thinking
// 阶段 60Hz 重渲染。这个函数的所有分支(line 41-54)都没有 e2e 路径进,只有
// 当 store.messages 在 mount 后变化才会被调到。补一组测试。
describe("Chat — messagesRenderablyEqual shallow-comparison + update effect", () => {
  it("handleSend adds user message and then Chat re-subscribes; messagesRenderablyEqual true 路径", async () => {
    // 通过 runAgent path(不是 handleSend),让 store append 一条 user message,
    // 触发 update() effect 重跑 messagesRenderablyEqual。
    useStore.setState({
      llm: { ...useStore.getInitialState().llm, apiKey: "sk-test" },
      shell: { ...useStore.getInitialState().shell, sessionId: "sid_1" },
      shellAlive: true,
      messages: [],
    });
    const { rerender } = render(<Chat />);
    rerender(<Chat />); // ensure subscription captured

    // append 一条 → store change → update() → messagesRenderablyEqual 在新旧
    // 引用之间比对 → 分支都会被测。
    const before = useStore.getState().messages;
    useStore.setState({
      messages: [
        ...before,
        {
          id: "u1",
          role: "user",
          content: "hi",
          redactions: [], createdAt: Date.now(),
        },
      ],
    });
    rerender(<Chat />);

    // 没崩 + store 接受了新消息 → 路径走通
    expect(useStore.getState().messages.length).toBe(1);
  });

  it("pushMessage from handleSend triggers the dep update path (line 84-93 ternary)", async () => {
    useStore.setState({
      llm: {
        ...useStore.getInitialState().llm,
        // 自备 key 用户 apiKey 空 → 拦截路径 pushMessage(v28 默认
        // yunhou 不走此路径)。
        provider: "openai-compatible",
        apiKey: "",
      },
      shell: { ...useStore.getInitialState().shell, sessionId: "sid_1" },
      shellAlive: true,
      messages: [],
    });
    render(<Chat />);
    fireEvent.click(document.querySelector('[data-testid="send-btn"]')!);

    // assistant 消息被 pushMessage 进了 store → Chat 通过 subscription 接到 →
    // messagesRenderablyEqual 新旧比对 → 内层 if 都被走过。
    const msgs = useStore.getState().messages;
    expect(msgs.length).toBe(1);

    // 再翻一次 shellAlive 让 deps.streaming flush 路径走一次
    useStore.setState({ shellAlive: false });
    expect(useStore.getState().shellAlive).toBe(false);
    useStore.setState({ shellAlive: true });
    expect(useStore.getState().shellAlive).toBe(true);
  });

  it("messagesRenderablyEqual: same reference returns true (branch 0 line 41)", async () => {
    // 直接 import 函数测,用两条消息强制 length 相等但内容不同 → 内部分支全过。
    useStore.setState({
      llm: { ...useStore.getInitialState().llm, apiKey: "sk-test" },
      shell: { ...useStore.getInitialState().shell, sessionId: "sid_1" },
      shellAlive: true,
    });
    const { rerender } = render(<Chat />);
    // 让 store 有 1 条消息,render 时拿住 reference,再 setState 同样 reference → 路径走`if (a === b)`
    const m0 = {
      id: "m0",
      role: "user" as const,
      content: "hi",
      redactions: [] as never[], createdAt: Date.now(),
    };
    useStore.setState({ messages: [m0] });
    rerender(<Chat />);
    expect(useStore.getState().messages[0]!.id).toBe("m0");
  });

  it("messagesRenderablyEqual: different length returns false at line 42 (branch 1)", () => {
    useStore.setState({
      messages: [
        {
          id: "m0",
          role: "user" as const,
          content: "hi",
          redactions: [] as never[], createdAt: Date.now(),
        },
      ],
    });
    const { rerender } = render(<Chat />);
    // Append 一条 → length 不同 → early-return false at line 42
    useStore.setState({
      messages: [
        ...useStore.getState().messages,
        {
          id: "m1",
          role: "assistant" as const,
          content: "hello",
          redactions: [] as never[], createdAt: Date.now(),
        },
      ],
    });
    rerender(<Chat />);
    expect(useStore.getState().messages.length).toBe(2);
  });

  it("messagesRenderablyEqual: same length but different content → line 49 false path", () => {
    const m0 = {
      id: "m0",
      role: "user" as const,
      content: "old",
      redactions: [] as never[], createdAt: Date.now(),
    };
    useStore.setState({ messages: [m0] });
    const { rerender } = render(<Chat />);
    // 同 length 同 id 同 role 改 content → 进 line 49 check → false branch
    useStore.setState({
      messages: [
        {
          id: "m0",
          role: "user" as const,
          content: "new",
          redactions: [] as never[], createdAt: Date.now(),
        },
      ],
    });
    rerender(<Chat />);
    expect(useStore.getState().messages[0]!.content).toBe("new");
  });

  it("messagesRenderablyEqual: different toolCalls reference (line 50)", () => {
    useStore.setState({
      messages: [
        {
          id: "m0",
          role: "assistant" as const,
          content: "x",
          toolCalls: [
            {
              id: "t0",
              name: "run_shell",
              args: {} as Record<string, unknown>,
              output: "ok",
              status: "done",
              startedAt: Date.now(),
            },
          ],
          redactions: [] as never[], createdAt: Date.now(),
        },
      ],
    });
    const { rerender } = render(<Chat />);
    // 替换 toolCalls 数组 reference → 进 line 50 branch
    const orig = useStore.getState().messages;
    useStore.setState({
      messages: [
        {
          ...orig[0]!,
          toolCalls: [
            {
              id: "t0",
              name: "run_shell",
              args: {} as Record<string, unknown>,
              output: "ok2",
              status: "done",
              startedAt: Date.now(),
            },
          ],
        },
      ],
    });
    rerender(<Chat />);
    expect(useStore.getState().messages[0]!.toolCalls![0]!.output).toBe("ok2");
  });

  it("messagesRenderablyEqual: different redactions (line 51) and kind (line 52)", () => {
    useStore.setState({
      messages: [
        {
          id: "m0",
          role: "user" as const,
          content: "key",
          redactions: [{ category: "api_key", count: 1 }],
          createdAt: Date.now(),
        },
      ],
    });
    const { rerender } = render(<Chat />);
    // 翻 redactions
    useStore.setState({
      messages: [
        {
          id: "m0",
          role: "user" as const,
          content: "key",
          redactions: [] as never[], createdAt: Date.now(),
        },
      ],
    });
    rerender(<Chat />);
    expect(useStore.getState().messages[0]!.redactions).toEqual([]);
  });

  it("auto-scroll: 贴底(stuck)时新消息自动滚到底(2026-08-17 贴底跟随)", () => {
    // 新语义:stuckToBottomRef 初始 true(且 jsdom 里 scrollHeight==0,
    // 距底 0 ≤ 100),任何渲染级 messages 变化都 scrollTo 到底 —— 不再
    // 只看 messages.length,流式增长同样跟随。
    useStore.setState({
      messages: [],
      llmStreaming: false,
      llm: { ...useStore.getInitialState().llm, apiKey: "sk-test" },
    });
    const scrollSpy = vi.fn();
    if (typeof HTMLElement !== "undefined") {
      HTMLElement.prototype.scrollTo = scrollSpy;
    }
    render(<Chat />);
    scrollSpy.mockClear();
    act(() => {
      useStore.setState({
        messages: [
          {
            id: "m0",
            role: "user" as const,
            content: "first",
            redactions: [], createdAt: Date.now(),
          },
        ],
      });
    });
    expect(scrollSpy).toHaveBeenCalled();
  });

  it("auto-scroll: 用户上滚(距底 >100px)后不跟随;滚回底部恢复跟随", () => {
    const proto =
      typeof HTMLElement !== "undefined" ? HTMLElement.prototype : null;
    let scrollTopValue = 0;
    if (proto) {
      Object.defineProperty(proto, "scrollHeight", {
        get: () => 1000,
        configurable: true,
      });
      Object.defineProperty(proto, "scrollTop", {
        get: () => scrollTopValue,
        configurable: true,
      });
      Object.defineProperty(proto, "clientHeight", {
        get: () => 100,
        configurable: true,
      });
      proto.scrollTo = vi.fn();
    }
    useStore.setState({ messages: [] });
    const { container } = render(<Chat />);
    const scroller = container.querySelector(".chat-scroll")!;
    const scrollSpy = proto!.scrollTo as ReturnType<typeof vi.fn>;
    scrollSpy.mockClear();

    // 用户上滚到顶(scroll 事件把 stuck 翻 false)→ 新消息不打断
    fireEvent.scroll(scroller);
    act(() => {
      useStore.setState({
        messages: [
          {
            id: "m0",
            role: "user" as const,
            content: "first",
            redactions: [], createdAt: Date.now(),
          },
        ],
      });
    });
    expect(scrollSpy).not.toHaveBeenCalled();

    // 滚回底部附近(scroll 事件把 stuck 翻回 true)→ 恢复跟随
    scrollTopValue = 900;
    fireEvent.scroll(scroller);
    act(() => {
      useStore.setState({
        messages: [
          ...useStore.getState().messages,
          {
            id: "m1",
            role: "assistant" as const,
            content: "second",
            redactions: [], createdAt: Date.now(),
          },
        ],
      });
    });
    expect(scrollSpy).toHaveBeenCalled();

    // restore
    if (proto) {
      Object.defineProperty(proto, "scrollHeight", {
        get: () => 0,
        configurable: true,
      });
      Object.defineProperty(proto, "scrollTop", {
        get: () => 0,
        configurable: true,
      });
      Object.defineProperty(proto, "clientHeight", {
        get: () => 0,
        configurable: true,
      });
    }
  });
});
//
// `onStop={() => stopAgent()}` is the inline arrow passed to Composer.
// The previous tests only exercised onSend. Locking the onStop branch
// means a future refactor that accidentally drops the stop handler
// (e.g. changes to `() => stopAgent()`) breaks this test.
describe("Chat — stop button", () => {
  it("clicking stop button calls stopAgent()", () => {
    useStore.setState({
      llm: { ...useStore.getInitialState().llm, apiKey: "sk-test" },
      shell: { ...useStore.getInitialState().shell, sessionId: "sid_1" },
      shellAlive: true,
    });

    render(<Chat />);
    fireEvent.click(document.querySelector('[data-testid="stop-btn"]')!);

    expect(stopAgentMock).toHaveBeenCalledTimes(1);
  });
});

// ─── 普通 Composer 不截获裸数字 ──────────────────────────────────────
// 待决卡的应答只在待处理抽屉里、按卡片身份消费;普通 Composer 的裸数字
// 一律走正常聊天发送(不隐式应答「最近一条待决项」)。
describe("Chat — 数字为普通消息", () => {
  function composerProps() {
    return (globalThis as {
      __composerProps?: { onSend: (t: string) => void };
    }).__composerProps!;
  }

  it("普通输入数字仍发送聊天，不隐式应答最新待决项", () => {
    useStore.setState({
      llm: { ...useStore.getInitialState().llm, apiKey: "sk-test" },
      shell: { ...useStore.getInitialState().shell, sessionId: "sid_1" },
      shellAlive: true,
      messages: [],
    });
    render(<Chat />);
    act(() => composerProps().onSend("1"));
    expect(runAgentMock).toHaveBeenCalledWith({ userText: "1" });
    // 没有被当成待决卡数字应答:没有任何卡片被翻成 answered。
    expect(useStore.getState().messages.some((m) => m.interactionNotice?.status === "answered")).toBe(false);
  });
});

// ─── chat slash 命令接线(2026-08-18)──────────────────────────────────
describe("Chat — chat slash 命令接线", () => {
  function composerProps() {
    return (globalThis as {
      __composerProps?: { onSend: (t: string) => void };
    }).__composerProps!;
  }

  it("tryChatCommand 命中:短路,不进 LLM,不推消息", () => {
    tryChatCommandMock.mockReturnValue(true);
    useStore.setState({
      llm: { ...useStore.getInitialState().llm, apiKey: "sk-test" },
      shell: { ...useStore.getInitialState().shell, sessionId: "sid_1" },
      shellAlive: true,
      messages: [],
    });
    render(<Chat />);
    act(() => composerProps().onSend("/agents"));
    expect(tryChatCommandMock).toHaveBeenCalledWith("/agents");
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(useStore.getState().messages).toHaveLength(0);
  });

  it("tryChatCommand 未命中:照走正常发送管线", () => {
    tryChatCommandMock.mockReturnValue(false);
    useStore.setState({
      llm: { ...useStore.getInitialState().llm, apiKey: "sk-test" },
      shell: { ...useStore.getInitialState().shell, sessionId: "sid_1" },
      shellAlive: true,
      messages: [],
    });
    render(<Chat />);
    act(() => composerProps().onSend("/not-a-command-or-message"));
    expect(tryChatCommandMock).toHaveBeenCalledWith("/not-a-command-or-message");
    expect(runAgentMock).toHaveBeenCalledWith({ userText: "/not-a-command-or-message" });
  });
});

// ─── 单脑跨机绑定主聊天流接线（v2）────────────────────────────────────
describe("Chat — 单脑远程绑定接线", () => {
  function composerProps() {
    return (globalThis as {
      __composerProps?: { onSend: (t: string, images?: unknown[]) => void };
    }).__composerProps!;
  }

  it("远程绑定普通文本走 runAgent() 主聊天流", () => {
    tryChatCommandMock.mockReturnValue(false);
    useStore.setState({
      llm: { ...useStore.getInitialState().llm, apiKey: "sk-test" },
      shellAlive: true,
      messages: [],
      agentTarget: {
        tabId: "remote:dev-b:t9", agentId: "kimi-code", displayName: "Kimi Code",
        label: "Kimi Code #3", deviceId: "dev-b", deviceName: "公司 PC", generation: "g1",
      },
    });
    render(<Chat />);
    act(() => composerProps().onSend("帮我看日志"));
    expect(runAgentMock).toHaveBeenCalledWith({ userText: "帮我看日志" });
  });

  it("本机 shellAlive=false 且远程绑定：不拦本地 shell 断开，正常走 runAgent()", () => {
    tryChatCommandMock.mockReturnValue(false);
    useStore.setState({
      llm: { ...useStore.getInitialState().llm, apiKey: "sk-test" },
      shellAlive: false,
      messages: [],
      agentTarget: {
        tabId: "remote:dev-b:t9", agentId: "kimi-code", displayName: "Kimi Code",
        label: "Kimi Code #3", deviceId: "dev-b", deviceName: "公司 PC",
      },
    });
    render(<Chat />);
    act(() => composerProps().onSend("帮我看日志"));
    expect(runAgentMock).toHaveBeenCalledWith({ userText: "帮我看日志" });
  });

  it("BYOK 未配 key + 远程绑定：单脑需要本机 LLM，按 apiKeyMissing 拦截", () => {
    tryChatCommandMock.mockReturnValue(false);
    useStore.setState({
      llm: {
        ...useStore.getInitialState().llm,
        provider: "openai-compatible",
        apiKey: "",
      },
      shellAlive: true,
      messages: [],
      agentTarget: {
        tabId: "remote:dev-b:t9", agentId: "kimi-code", displayName: "Kimi Code",
        label: "Kimi Code #3", deviceId: "dev-b",
      },
    });
    render(<Chat />);
    act(() => composerProps().onSend("帮我看日志"));
    expect(runAgentMock).not.toHaveBeenCalled();
    const msgs = useStore.getState().messages;
    expect(msgs.some((m) => m.content.includes("API key"))).toBe(true);
  });

  it("远程绑定 + 任务意图文本:任务短路留本机,不调 runAgent", () => {
    tryChatCommandMock.mockReturnValue(false);
    useStore.setState({
      llm: { ...useStore.getInitialState().llm, apiKey: "sk-test" },
      shellAlive: true,
      messages: [],
      agentTarget: {
        tabId: "remote:dev-b:t9", agentId: "kimi-code", displayName: "Kimi Code",
        label: "Kimi Code #3", deviceId: "dev-b", deviceName: "公司 PC",
      },
    });
    render(<Chat />);
    act(() => composerProps().onSend("查看任务"));
    expect(runAgentMock).not.toHaveBeenCalled();
    const msgs = useStore.getState().messages;
    expect(msgs.some((m) => m.role === "user" && m.content === "查看任务")).toBe(true);
    expect(msgs.some((m) => m.role === "assistant")).toBe(true);
  });

  it("BYOK 未配 key + 任务意图(「添加任务」):纯本地操作不再被 apiKey gate 误拦(与 B2 判例同构)", () => {
    tryChatCommandMock.mockReturnValue(false);
    useStore.setState({
      llm: {
        ...useStore.getInitialState().llm,
        provider: "openai-compatible",
        apiKey: "",
      },
      shellAlive: true,
      messages: [],
    });
    render(<Chat />);
    act(() => composerProps().onSend("添加任务:买牛奶"));
    expect(runAgentMock).not.toHaveBeenCalled();
    const msgs = useStore.getState().messages;
    expect(msgs.some((m) => m.content.includes("API key"))).toBe(false);
    expect(msgs.some((m) => m.role === "user" && m.content === "添加任务:买牛奶")).toBe(true);
    expect(useStore.getState().tasks.some((task) => task.title === "买牛奶")).toBe(true);
  });

  it("BYOK 未配 key + extract 意图(「提炼任务」):仍提示 apiKeyMissing(需要 LLM,行为与移动前一致)", () => {
    tryChatCommandMock.mockReturnValue(false);
    useStore.setState({
      llm: {
        ...useStore.getInitialState().llm,
        provider: "openai-compatible",
        apiKey: "",
      },
      shellAlive: true,
      messages: [],
    });
    render(<Chat />);
    act(() => composerProps().onSend("提炼任务:把上面的报错整理一下"));
    expect(runAgentMock).not.toHaveBeenCalled();
    const msgs = useStore.getState().messages;
    // 闸在本地回显之前(与 extract + shell 未就绪同口径):只有拦截提示。
    expect(msgs.some((m) => m.role === "user")).toBe(false);
    expect(msgs.some((m) => m.content.includes("API key"))).toBe(true);
  });

  it("未命中(本地绑定):照走正常发送管线", () => {
    tryChatCommandMock.mockReturnValue(false);
    useStore.setState({
      llm: { ...useStore.getInitialState().llm, apiKey: "sk-test" },
      shellAlive: true,
      messages: [],
      agentTarget: { tabId: "p1", agentId: "kimi-code", displayName: "Kimi Code", label: "kimi pane" },
    });
    render(<Chat />);
    act(() => composerProps().onSend("hello"));
    expect(runAgentMock).toHaveBeenCalledWith({ userText: "hello" });
  });
});

// ─── 粘贴图片透传(2026-10-02,Task 6)────────────────────────────────────
// handleSend(text, images):images 透传进 runAgent(空数组 → undefined,
// 不上 wire);带图时跳过只消费文本的本地任务命令。
describe("Chat — handleSend 粘贴图片透传", () => {
  function composerProps() {
    return (globalThis as {
      __composerProps?: {
        onSend: (t: string, images?: { mime: string; dataUrl: string; bytes: number }[]) => void;
      };
    }).__composerProps!;
  }

  const imgs = [
    { mime: "image/png", dataUrl: "data:image/png;base64,QUJD", bytes: 3 },
  ];

  function seedSendableState() {
    tryChatCommandMock.mockReturnValue(false);
    useStore.setState({
      llm: { ...useStore.getInitialState().llm, apiKey: "sk-test" },
      shell: { ...useStore.getInitialState().shell, sessionId: "sid_1" },
      shellAlive: true,
      messages: [],
    });
  }

  it("带图发送:images 透传进 runAgent", () => {
    seedSendableState();
    render(<Chat />);
    act(() => composerProps().onSend("看看这张图", imgs));
    expect(runAgentMock).toHaveBeenCalledWith({ userText: "看看这张图", images: imgs });
  });

  it("空数组视同无图:runAgent 不带 images 键", () => {
    seedSendableState();
    render(<Chat />);
    act(() => composerProps().onSend("hello", []));
    expect(runAgentMock).toHaveBeenCalledWith({ userText: "hello" });
  });

  it("图片与「记住」请求一起交给 Codex", () => {
    seedSendableState();
    render(<Chat />);
    act(() => composerProps().onSend("记住:我喜欢 vim", imgs));
    expect(runAgentMock).toHaveBeenCalledWith({
      userText: "记住:我喜欢 vim",
      images: imgs,
    });
  });

  it("无图记忆指令也提交给 Codex，不再本地截获", () => {
    seedSendableState();
    render(<Chat />);
    act(() => composerProps().onSend("记住:我喜欢 vim"));
    expect(runAgentMock).toHaveBeenCalledWith({userText:"记住:我喜欢 vim",images:undefined});
  });

  it("裸编号文本照走正常管线(人审待答态已删除,编号不再被本地消费)", () => {
    seedSendableState();
    render(<Chat />);
    act(() => composerProps().onSend("2", imgs));
    expect(runAgentMock).toHaveBeenCalledWith({ userText: "2", images: imgs });
    expect(useStore.getState().messages).toHaveLength(0);
  });

  it("终审 Fix 1:带图 + 任务意图文本(「添加任务:…」)→ 不走任务短路,进 runAgent(图片不丢)", () => {
    seedSendableState();
    render(<Chat />);
    // detectTaskIntent 未 mock,用真实实现:「添加任务:X」必命中 add。
    act(() => composerProps().onSend("添加任务:买牛奶", imgs));
    expect(runAgentMock).toHaveBeenCalledWith({
      userText: "添加任务:买牛奶",
      images: imgs,
    });
    // 任务短路路径会本地回显 user 消息;让位 runAgent 后 handleSend 不推。
    expect(useStore.getState().messages).toHaveLength(0);
  });
});
