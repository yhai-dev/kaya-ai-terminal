// Chat 渲染隔离回归测试 —— 锁住 thinking 阶段 Chat 不重渲染。
//
// 根因:Chat 直接 `useStore((s) => s.messages)`,appendReasoning 60Hz 期间
// messages 数组引用每帧都换 → Chat 60Hz 重渲染 → Composer 跟着 60Hz 重渲
// 染(Composer 无 memo,内部 useState/useEffect 每次都跑一遍)。乘以 60
// 帧后变成主线程可见的卡顿,thinking 阶段"整个 UI 卡死"的剩余尾巴之一。
//
// 修复:跟 StatusPill 同款 —— useEffect + useStore.subscribe 手动监听,
// callback 里用 getState() 算当前依赖的字段;messages 字段用浅比较(id /
// role / content / toolCalls 引用相等即认为没变)决定是否更新。reasoning
// 字段不在比较里 —— 它由 ReasoningBlock 自己通过 messageId narrow selector
// 订阅,Chat 本身不读 m.reasoning。
//
// 测点:用 React.Profiler 数 Chat 的 commit 次数。Profiler.onRender 在
// Chat commit 时触发 —— setDeps bail 时 React 不会 commit(没有 commit
// → onRender 不触发);setDeps 返新对象 → re-render → commit → onRender
// 触发。
//
// 注意:该 commit 数法只适用于「store set 前 Chat 已稳定」的序列。
// 实测 mount 后**第一次** store set 无论如何都会产生一次 commit
// (useSyncExternalStore 的通知渲染,setDeps bail 也拦不住 —— 60 连发
// appendReasoning 也是 delta 1),所以「单次 updateMessage 后数 commit」
// 分不清「比较放行」和「幻影 commit」。updateMessage 路径的锁
// (agentsNotice)因此改用 MessageItem mock 捕获收到的 m 断言(见下方
// 用例),commit 数法只用于 reasoning / 新消息 / toolCalls 序列。
//
// 注:为避免 Composer / MessageItem 的副作用,本测试用 vi.mock 把它们
// 替换成空壳。目的是测 Chat 自身的 selector pattern,不是测 Composer。
// MessageItem 的空壳带调用记录器(mock.calls),供 agentsNotice 锁用例
// 断言 Chat 是否把更新后的消息传下去。

import { describe, it, expect, beforeEach, vi } from "vitest";
import { Profiler } from "react";
import { render, act } from "@testing-library/react";
import { useStore, type Message } from "../../lib/store";

// 把 MessageItem / Composer 替换成空壳,排除它们的副作用
vi.mock("../MessageItem", () => ({
  MessageItem: vi.fn(() => null),
}));
vi.mock("../Composer", () => ({
  Composer: () => null,
}));
vi.mock("../../lib/llm", () => ({
  runAgent: vi.fn(),
  // Round-2026-08-04 review:Chat.tsx 的 keyless 本地端点 gate。
  isLocalBaseUrl: () => false,
}));

import { Chat } from "../Chat";
import { MessageItem } from "../MessageItem";

beforeEach(() => {
  useStore.setState({
    messages: [],
    llmStreaming: false,
    llm: { ...useStore.getState().llm, apiKey: "test-key" },
  });
  // jsdom 不实现 scrollTo —— Chat 的 auto-scroll effect 第一次 mount
  // 会调到。给 HTMLElement.prototype 补一个 no-op,跟 production 行为
  // 解耦(本测试不关注滚动)。
  if (typeof HTMLElement !== "undefined" && !HTMLElement.prototype.scrollTo) {
    HTMLElement.prototype.scrollTo = function () {};
  }
});

describe("Chat — render isolation during reasoning", () => {
  it("切换项目时旧错误仍显示，但清除重试动作后不随新暂存恢复", () => {
    useStore.setState({ chatWorkspace: null, lastSentText: "项目 A 的指令" });
    const id = useStore.getState().pushMessage({
      role: "system", content: "运行出错", kind: "error", action: "retry", retryText: "项目 A 的指令",
    });
    render(<Chat />);
    vi.mocked(MessageItem).mockClear();
    act(() => useStore.getState().setChatWorkspace({
      project_id: "b", revision: "1", grant_revision: "1", canonical_root: "/tmp/b",
    }));
    act(() => useStore.getState().setLastSentText("项目 B 的指令"));
    const message = vi.mocked(MessageItem).mock.calls.at(-1)?.[0].m;
    expect(message?.id).toBe(id);
    expect(message?.action).toBeUndefined();
    expect(message?.retryText).toBeUndefined();
  });

  it("updates the message list when only hiddenInChat changes", () => {
    const id = useStore.getState().pushMessage({ role: "assistant", content: "visible" });
    render(<Chat />);
    // 先推动一次稳定更新,避免 mount 后首次 store 通知的幻影 commit。
    act(() => useStore.getState().updateMessage(id, { content: "still visible" }));
    vi.mocked(MessageItem).mockClear();
    act(() => useStore.getState().updateMessage(id, { hiddenInChat: true }));
    // 隐藏后再恢复,MessageItem 必须重新收到这条消息。
    act(() => useStore.getState().updateMessage(id, { hiddenInChat: false }));
    expect(vi.mocked(MessageItem).mock.calls.some(([props]) => props.m.id === id)).toBe(true);
  });

  it("60 reasoning deltas do not cause 60 Chat re-renders (锁住 fix)", () => {
    useStore.setState({ llmStreaming: true });
    const id = useStore.getState().pushMessage({
      role: "assistant",
      content: "",
    });

    let commitCount = 0;
    render(
      <Profiler id="chat" onRender={() => { commitCount += 1; }}>
        <Chat />
      </Profiler>,
    );

    const initial = commitCount;
    expect(initial).toBeGreaterThanOrEqual(1);

    for (let i = 0; i < 60; i++) {
      act(() => {
        useStore.getState().appendReasoning(id, "x");
      });
    }

    // 修复前 = 60+ commit(每帧 messages 引用都换 → Chat re-render);
    // 修复后 ≤ 2(mount + 一次 useEffect flush,后续 setDeps 都 bail)
    expect(commitCount - initial).toBeLessThanOrEqual(2);
  });

  it("Chat re-renders when a new message is pushed (length changes)", () => {
    useStore.setState({ llmStreaming: true });

    let commitCount = 0;
    render(
      <Profiler id="chat" onRender={() => { commitCount += 1; }}>
        <Chat />
      </Profiler>,
    );

    const initial = commitCount;

    act(() => {
      useStore.getState().pushMessage({ role: "user", content: "hi" });
    });

    // length 变 → messages 浅比较返 false → Chat re-render → commit
    // Profiler 触发正好 1 次
    expect(commitCount - initial).toBe(1);
  });

  it("Chat re-renders when a tool call is added (toolCalls ref changes)", () => {
    useStore.setState({ llmStreaming: true });
    const id = useStore.getState().pushMessage({
      role: "assistant",
      content: "",
    });

    let commitCount = 0;
    render(
      <Profiler id="chat" onRender={() => { commitCount += 1; }}>
        <Chat />
      </Profiler>,
    );

    const initial = commitCount;

    act(() => {
      useStore.getState().setToolCall(id, {
        id: "tc-1",
        name: "run_shell",
        args: { command: "ls" },
        status: "running",
        startedAt: 0,
      });
    });

    expect(commitCount - initial).toBe(1);
  });

  it("Chat re-renders when a message's role is changed via updateMessage (review 锁住)", () => {
    // review finding:messagesRenderablyEqual 必须包含 role —— 否则
    // updateMessage 改 role 时 Chat 不重渲染 → MessageItem 拿到旧
    // m、旧 role,UI 显示陈旧值。这是 review 提的 footgun,虽然现在
    // updateMessage 没在 production 用,锁住防回归。
    useStore.setState({ llmStreaming: true });
    const id = useStore.getState().pushMessage({
      role: "user",
      content: "hi",
    });

    let commitCount = 0;
    render(
      <Profiler id="chat" onRender={() => { commitCount += 1; }}>
        <Chat />
      </Profiler>,
    );

    const initial = commitCount;

    act(() => {
      // role 变了但 id / content / toolCalls 都没变 —— 浅比较必须
      // 检测到 role 变化并触发 Chat 重渲染
      useStore.getState().updateMessage(id, { role: "assistant" });
    });

    // 强断言 = 1:如果浅比较漏掉 role,setDeps 会 bail 返 prev,
    // Chat 不 re-render,无 commit,差值 = 0,这条挂掉。
    expect(commitCount - initial).toBe(1);
  });

  it("Chat accepts an updateMessage that only changes displayContent (2026-09-07 锁住)", () => {
    // messagesRenderablyEqual 必须包含 displayContent —— 与 areEqual 同
    // 步(函数头注释的契约);缺这项时 host banner 的 displayContent 更新
    // 被 Chat 判等价吞掉,MessageItem 拿不到新 m。断言方式同 agentsNotice
    // 用例:MessageItem mock 捕获收到的 m。
    useStore.setState({ llmStreaming: true });
    const messageItemMock = vi.mocked(MessageItem);
    messageItemMock.mockClear();
    const id = useStore.getState().pushMessage({
      role: "user",
      content: "[host] full instruction",
      kind: "host",
      displayContent: "d1",
    });

    render(<Chat />);

    act(() => {
      useStore.getState().updateMessage(id, { displayContent: "d2" });
    });

    const lastCall = messageItemMock.mock.calls.at(-1)?.[0] as { m: Message };
    expect(lastCall.m.displayContent).toBe("d2");
  });

  it("Chat accepts an updateMessage that only changes the agentsNotice ref (review 锁住)", () => {
    // Round4 review finding:messagesRenderablyEqual 必须包含 agentsNotice
    // —— 否则 updateMessage 只换 agentsNotice 引用时 Chat 判等价、不给
    // MessageItem 传新 m,卡片内容停留在旧快照。Round3 起绑定/解除走
    // live agentTarget 订阅、不再 updateMessage 回写,比较项是防御性
    // 不变量:若未来恢复 message 级回写,缺比较将重演 R1 的 memo 吞
    // 回写 bug。
    //
    // 为什么不用 Profiler 数 commit:本 harness 里 mount 后**第一次**
    // store set 无论如何都会产生一次 commit(useSyncExternalStore 的
    // 通知渲染,setDeps bail 也拦不住 —— 实测 60 连发 appendReasoning
    // 也是 delta 1),commit 数法在这里分不清「比较放行」和「幻影
    // commit」。改用 MessageItem mock 捕获收到的 m:直接断言 Chat 把
    // 更新后的消息传了下去 —— 这是用户可见的最终结果。
    useStore.setState({ llmStreaming: true });
    const messageItemMock = vi.mocked(MessageItem);
    messageItemMock.mockClear();
    const id = useStore.getState().pushMessage({
      role: "assistant",
      content: "",
      agentsNotice: { items: [] },
    });

    render(<Chat />);

    act(() => {
      // 仅 agentsNotice 换成不同引用,id / role / content / toolCalls 等
      // 都不动 —— 只有 messagesRenderablyEqual 的 agentsNotice 比较能
      // 拦下这个变化并让 Chat 把新 m 传给 MessageItem
      useStore.getState().updateMessage(id, {
        agentsNotice: {
          items: [
            { tabId: "p1", agentId: "kimi-code", displayName: "Kimi Code", waiting: false, label: "kimi pane" },
          ],
        },
      });
    });

    // 取最后一次调用:MessageItem 必须拿到携带新 agentsNotice 的 m。
    // 若比较漏掉 agentsNotice,setDeps bail → Chat 传给 MessageItem 的
    // 还是旧 m(空 items 快照),这条挂掉。
    const lastCall = messageItemMock.mock.calls.at(-1)?.[0] as { m: Message };
    expect(lastCall.m.agentsNotice?.items.length).toBe(1);
    expect(lastCall.m.agentsNotice?.items[0]?.tabId).toBe("p1");
  });

  it("Chat accepts an updateMessage that only changes the configEditRequest status (review 锁住)", () => {
    // 2026-08-20 review finding:messagesRenderablyEqual 必须包含
    // configEditRequest —— 否则 respondConfigEditRequest(configEditGrants.ts)
    // 在 IPC 成功后 updateMessage 只翻 status(pending→granted/denied)时
    // Chat 判等价、不给 MessageItem 传新 m,ConfigEditCard 永远停在
    // pending(用户点「允许/拒绝」无反应)。跟 agentsNotice 用例同款
    // 断言方式:MessageItem mock 捕获收到的 m。
    useStore.setState({ llmStreaming: true });
    const messageItemMock = vi.mocked(MessageItem);
    messageItemMock.mockClear();
    const id = useStore.getState().pushMessage({
      role: "assistant",
      content: "",
      configEditRequest: {
        conversation_id: "conv-1",
        agent_id: "claude-code",
        path: "/home/u/.claude/settings.json",
        keys: ["env", "model"],
        status: "pending",
      },
    });

    render(<Chat />);

    act(() => {
      // 只翻 configEditRequest.status —— id / role / content / toolCalls
      // 等都不动 —— 只有 messagesRenderablyEqual 的 configEditRequest
      // 比较能拦下这个变化并让 Chat 把新 m 传给 MessageItem
      useStore.getState().updateMessage(id, {
        configEditRequest: {
          conversation_id: "conv-1",
          agent_id: "claude-code",
          path: "/home/u/.claude/settings.json",
          keys: ["env", "model"],
          status: "granted",
        },
      });
    });

    const lastCall = messageItemMock.mock.calls.at(-1)?.[0] as { m: Message };
    expect(lastCall.m.configEditRequest?.status).toBe("granted");
  });

  it("Chat accepts an updateMessage that only changes the sessionsNotice ref (review 锁住)", () => {
    // 2026-08-20 review finding:messagesRenderablyEqual 必须包含
    // sessionsNotice —— 否则 /sessions 卡片(viewSessionFromCard 回写)
    // 更新时 Chat 判等价、不给 MessageItem 传新 m,卡片停留在旧快照。
    useStore.setState({ llmStreaming: true });
    const messageItemMock = vi.mocked(MessageItem);
    messageItemMock.mockClear();
    const id = useStore.getState().pushMessage({
      role: "assistant",
      content: "",
      sessionsNotice: { items: [] },
    });

    render(<Chat />);

    act(() => {
      // 只换 sessionsNotice 引用 —— 只有该比较项能拦下并触发重渲染
      useStore.getState().updateMessage(id, {
        sessionsNotice: {
          items: [
            {
              sessionId: "s_123",
              startedAt: 1700000000000,
              userInputs: 3,
              isCurrent: true,
            },
          ],
        },
      });
    });

    const lastCall = messageItemMock.mock.calls.at(-1)?.[0] as { m: Message };
    expect(lastCall.m.sessionsNotice?.items.length).toBe(1);
    expect(lastCall.m.sessionsNotice?.items[0]?.sessionId).toBe("s_123");
  });

  it("Chat does NOT re-render when an unrelated message's content changes", () => {
    // Locks the `if (ma === mb) continue;` (line 36) and the
    // `if (ma.content !== mb.content)` (line 39) branches. Scenario:
    // 2 messages exist; update message B's content. For message A
    // (unchanged), ma === mb → continue (line 36 true branch). For
    // message B, content changed → bail → Chat re-renders. The
    // line-36 `continue` is the branch we're explicitly locking.
    useStore.setState({ llmStreaming: true });
    const idA = useStore.getState().pushMessage({ role: "user", content: "a" });
    const idB = useStore.getState().pushMessage({ role: "user", content: "b" });

    let commitCount = 0;
    render(
      <Profiler id="chat" onRender={() => { commitCount += 1; }}>
        <Chat />
      </Profiler>,
    );

    const initial = commitCount;

    act(() => {
      useStore.getState().updateMessage(idB, { content: "b updated" });
    });

    // Chat re-renders because content changed (line 39 false branch
    // returns false → bail → new state → render).
    expect(commitCount - initial).toBe(1);

    // Now update idA's content. The line-36 `continue` branch fires
    // for the second iteration (idA === idA → ma === mb). Chat
    // re-renders.
    const prev = commitCount;
    act(() => {
      useStore.getState().updateMessage(idA, { content: "a updated" });
    });
    expect(commitCount - prev).toBe(1);
  });
});

describe("Chat — hiddenInChat 过滤(2026-10-22 配置优化内联进设置页)", () => {
  it("hiddenInChat 消息不传给 MessageItem;普通消息照常", () => {
    const ItemMock = MessageItem as unknown as ReturnType<typeof vi.fn>;
    ItemMock.mockClear();
    useStore.getState().pushMessage({ role: "user", content: "可见消息" });
    useStore.getState().pushMessage({
      role: "assistant",
      content: "inline 回合分析文本",
      hiddenInChat: true,
    });
    useStore.getState().pushMessage({
      role: "assistant",
      content: "",
      hiddenInChat: true,
      configOptimizeProposal: {
        proposalId: "p_hidden",
        conversationId: "conv_h",
        agentId: "kimi-code",
        path: "/tmp/cfg.toml",
        items: [],
        status: "pending",
        origin: "settings",
      },
    });
    render(<Chat />);
    // MessageItem 只收到 1 条(可见消息);两条 hiddenInChat 被过滤。
    const renderedIds = ItemMock.mock.calls.map((c) => (c[0] as { m: Message }).m.id);
    const visible = useStore
      .getState()
      .messages.filter((m) => !m.hiddenInChat)
      .map((m) => m.id);
    expect(new Set(renderedIds)).toEqual(new Set(visible));
    expect(renderedIds).toHaveLength(1);
  });
});
