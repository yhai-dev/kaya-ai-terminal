import { toastWarningMock } from "../../test/setup";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

// mock 方式同 controlGrants.test.ts:vi.spyOn 替换同一模块实例上的导出
// (vi.mock 整模块替换会被 setup.ts 的 hoisted import 链绕过)。
// ../llm 则相反:configEditGrants 只在 respond 时动态 import("./llm"),
// 与 controlGrants 同一考虑,用工厂 mock 干净拦截(见 controlGrants.test.ts
// 头注释)。

const runAgentMock = vi.hoisted(() => vi.fn());
vi.mock("../llm", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../llm")>();
  return { ...orig, runAgent: runAgentMock };
});

import {
  __deferredResumesForTests,
  __resetConfigEditGrantsForTests,
  handleConfigEditRequest,
  respondConfigEditRequest,
} from "../configEditGrants";
import { useStore } from "../store";
import * as tauri from "../tauri";
import { toast } from "../toast";

const EVT = {
  conversation_id: "conv-1",
  agent_id: "claude-code",
  path: "/home/u/.claude/settings.json",
  keys: ["env", "model"],
};

/** 消息流里第一张(通常也是唯一新追加的)配置修改授权卡片。 */
function firstCard() {
  return useStore.getState().messages.find((m) => m.configEditRequest);
}

/** 消息流里最后一张配置修改授权卡片(同 (conv, agent) 的新请求会把旧卡
 *  翻 superseded,新卡追加在后面)。 */
function lastCard() {
  const cards = useStore.getState().messages.filter((m) => m.configEditRequest);
  return cards[cards.length - 1];
}

describe("configEditGrants", () => {
  beforeEach(async () => {
    // 先完成动态mock工厂，避免旧用例尚在import时进入restoreAllMocks。
    await import("../llm");
    __resetConfigEditGrantsForTests();
    // currentConversationId 设为 conv-1:孤儿对账只给「活着的
    // conversation」补卡(round-2 review Minor-3),死 conversation 的
    // 条目直接清掉。多数用例模拟 conv-1 正在进行中。
    // llmStreaming/shellAlive 也复位,防止并发/顺序混跑时其他测试的
    // 共享 store 脏态让 auto-resume 分支被跳过(R3 全量套件稳定性修复)。
    useStore.setState({
      messages: [],
      currentConversationId: "conv-1",
      llmStreaming: false,
      shellAlive: true,
    });
    vi.spyOn(tauri, "agentConfigEditRespond").mockResolvedValue(undefined);
    // 授权落定会补 host 回合(2026-08-23,同 controlGrants 的 2026-08-17
    // 修复):全文件拦掉 runAgent,否则任何 allow 用例都会把真实回合
    // 跑起来(污染 llmStreaming 等)。
    runAgentMock.mockClear();
    runAgentMock.mockResolvedValue(undefined);
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("appends a pending config-edit card message without responding", async () => {
    await handleConfigEditRequest(EVT);
    const card = firstCard();
    expect(card?.configEditRequest).toMatchObject({
      conversation_id: "conv-1",
      agent_id: "claude-code",
      path: "/home/u/.claude/settings.json",
      keys: ["env", "model"],
      status: "pending",
    });
    expect(tauri.agentConfigEditRespond).not.toHaveBeenCalled();
  });

  it("supersedes the previous pending card of the same (conversation, agent)", async () => {
    await handleConfigEditRequest(EVT);
    await handleConfigEditRequest({ ...EVT, keys: ["model"] });
    const cards = useStore.getState().messages.filter((m) => m.configEditRequest);
    expect(cards).toHaveLength(2);
    expect(cards[0].configEditRequest?.status).toBe("superseded");
    expect(cards[1].configEditRequest?.status).toBe("pending");
  });

  it("别的 conversation 的 pending 卡片不被 supersede", async () => {
    await handleConfigEditRequest(EVT);
    await handleConfigEditRequest({ ...EVT, conversation_id: "conv-2" });
    const cards = useStore.getState().messages.filter((m) => m.configEditRequest);
    expect(cards).toHaveLength(2);
    expect(cards[0].configEditRequest?.status).toBe("pending");
    expect(cards[1].configEditRequest?.status).toBe("pending");
  });

  it("respondConfigEditRequest(true) responds and flips granted", async () => {
    await handleConfigEditRequest(EVT);
    const card = firstCard()!;
    await respondConfigEditRequest(card.id, true);
    expect(tauri.agentConfigEditRespond).toHaveBeenCalledWith(
      "conv-1",
      "claude-code",
      true,
      ["env", "model"],
    );
    expect(
      useStore.getState().messages.find((m) => m.id === card.id)?.configEditRequest
        ?.status,
    ).toBe("granted");
  });

  it("respondConfigEditRequest(false) flips denied", async () => {
    await handleConfigEditRequest(EVT);
    const card = firstCard()!;
    await respondConfigEditRequest(card.id, false);
    expect(tauri.agentConfigEditRespond).toHaveBeenCalledWith(
      "conv-1",
      "claude-code",
      false,
      ["env", "model"],
    );
    expect(
      useStore.getState().messages.find((m) => m.id === card.id)?.configEditRequest
        ?.status,
    ).toBe("denied");
  });

  it("respond 的 await 期间被 superseded 时不回写状态", async () => {
    await handleConfigEditRequest(EVT);
    const card = firstCard()!;
    let release!: () => void;
    vi.mocked(tauri.agentConfigEditRespond).mockImplementation(
      () =>
        new Promise<void>((resolve) => {
          release = resolve;
        }),
    );
    const pending = respondConfigEditRequest(card.id, true);
    useStore.getState().updateMessage(card.id, {
      configEditRequest: { ...card.configEditRequest!, status: "superseded" },
    });
    release();
    await pending;
    expect(
      useStore.getState().messages.find((m) => m.id === card.id)?.configEditRequest
        ?.status,
    ).toBe("superseded");
  });

  it("respondConfigEditRequest on a non-pending card is a no-op", async () => {
    await handleConfigEditRequest(EVT);
    const card = firstCard()!;
    await respondConfigEditRequest(card.id, true);
    vi.mocked(tauri.agentConfigEditRespond).mockClear();
    await respondConfigEditRequest(card.id, false);
    expect(tauri.agentConfigEditRespond).not.toHaveBeenCalled();
    expect(
      useStore.getState().messages.find((m) => m.id === card.id)?.configEditRequest
        ?.status,
    ).toBe("granted");
  });

  // 2026-08-23 修复:授权落定自动补 host 回合 —— 此前批准 agent_config
  // edit 后 chat 停住,必须用户再发一句 LLM 才会重试(请求授权的回合
  // 早已结束,批准只写 Rust 侧授权态)。与 controlGrants.ts 的
  // 2026-08-17 修复同款。
  it("respondConfigEditRequest(true) 授权落定后自动补 host 回合请 LLM 重试", async () => {
    await handleConfigEditRequest(EVT);
    const card = firstCard()!;
    await respondConfigEditRequest(card.id, true);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1), { timeout: 5_000 });
    const arg = runAgentMock.mock.calls[0]![0];
    expect(arg.messageKind).toBe("host");
    expect(arg.userText).toContain("重试");
    expect(arg.userText).toContain("claude-code");
    expect(arg.userText).toContain("/home/u/.claude/settings.json");
    // 2026-09-07(简单有效):displayText 只含一句事实,不含 LLM 指令。
    // 2026-09-07(review round-3 G-3):displayText 不再重复卡片终态行的
    // agent/路径细节(卡片已展示),只留「继续」语义。
    expect(arg.displayText).toBe("已允许修改配置,正在让 AI 继续…");
    expect(arg.displayText).not.toContain("claude-code");
    expect(arg.displayText).not.toContain("terminal_read");
  });

  it("卡片 conversation_id 为空串:fail-closed 不补回合,给手动继续指引", async () => {
    const warnSpy = vi.spyOn(toast, "warning").mockImplementation(() => {});
    await handleConfigEditRequest({ ...EVT, conversation_id: "" });
    const card = firstCard()!;
    await respondConfigEditRequest(card.id, true);
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(warnSpy).toHaveBeenCalledWith(
      "已允许修改配置,但未能自动继续;请随便发一句话(如「继续」)让 AI 重试",
    );
  });

  it("卡片属于另一个会话:不补回合,给「回到原会话」指引", async () => {
    const warnSpy = vi.spyOn(toast, "warning").mockImplementation(() => {});
    await handleConfigEditRequest(EVT);
    const card = firstCard()!;
    useStore.getState().setCurrentConversationId("conv-other");
    await respondConfigEditRequest(card.id, true);
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(warnSpy).toHaveBeenCalledWith(
      "这张授权卡属于另一个会话(IM / 远端),本会话不会自动补发;请回到原会话回复「继续」,或在本会话重新发起",
    );
  });

  it("respondConfigEditRequest(false) 拒绝时不补回合", async () => {
    await handleConfigEditRequest(EVT);
    const card = firstCard()!;
    await respondConfigEditRequest(card.id, false);
    await new Promise((r) => setTimeout(r, 0)); // 让动态 import 有机会落地
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  // 2026-10-23 #129(item 96):回合在跑时批准不再「跳过即丢」—— 登记
  // deferred,等 llmStreaming 沿补发(此前编辑永久丢失,卡片却翻 granted)。
  it("回合在跑时授权落定:登记 deferred,立刻不补回合(沿到达后补发)", async () => {
    const infoSpy = vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setLLMStreaming(true);
    await handleConfigEditRequest(EVT);
    const card = firstCard()!;
    await respondConfigEditRequest(card.id, true);
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(infoSpy).toHaveBeenCalledWith(
      "已允许修改配置,当前回合结束后会自动让 AI 继续",
    );
    // 回合结束沿 → 自动补发(这才是「编辑不丢」的兑现点)。
    useStore.getState().setLLMStreaming(false);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1), { timeout: 5_000 });
    const arg = runAgentMock.mock.calls[0]![0];
    expect(arg.messageKind).toBe("host");
    expect(arg.userText).toContain("claude-code");
  });

  it("deferred 补发时已换会话:不补发 + 手动继续提示", async () => {
    const warningSpy = vi.spyOn(toast, "warning").mockImplementation(() => {});
    useStore.getState().setLLMStreaming(true);
    await handleConfigEditRequest(EVT);
    const card = firstCard()!;
    await respondConfigEditRequest(card.id, true); // 登记 conv-1
    useStore.getState().setCurrentConversationId("conv-other");
    useStore.getState().setLLMStreaming(false);
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(warningSpy).toHaveBeenCalledWith(
      "已允许修改配置,但未能自动继续;请随便发一句话(如「继续」)让 AI 重试",
    );
  });

  // 孤儿对账 + round-2 review Minor-3:startNewChatSession 重置
  // currentConversationId 后,旧 conversation 的 pending 条目是死会话
  // 残留 —— 不补卡(补出来点了也是授权给死会话,UX 噪音),条目直接
  // 清掉;新会话的 LLM 需要时会重新请求(PRIVACY:「新会话会重新询问」)。
  it("新会话重置 currentConversationId 后:死 conversation 的孤儿不补卡、条目清除", async () => {
    await handleConfigEditRequest(EVT);
    useStore.getState().startNewChatSession();
    expect(
      useStore.getState().messages.filter((m) => m.configEditRequest),
    ).toHaveLength(0);
    // 条目已清:后续 messages 变化也不会再复活这张卡
    useStore.getState().pushMessage({ role: "user", content: "hi" });
    expect(
      useStore.getState().messages.filter((m) => m.configEditRequest),
    ).toHaveLength(0);
    expect(tauri.agentConfigEditRespond).not.toHaveBeenCalled();
  });

  // 活着的 conversation(currentConversationId 未变)下卡片被淘汰时
  // 仍自动重发,用户仍可 respond。
  it("messages 被清空但 conversation 还活着:pending 卡片自动重发,用户仍可 respond", async () => {
    await handleConfigEditRequest(EVT);
    useStore.setState({ messages: [] }); // conversation 未换,仅消息流清空
    const card = firstCard();
    expect(card?.configEditRequest).toMatchObject({
      conversation_id: "conv-1",
      agent_id: "claude-code",
      status: "pending",
    });
    await respondConfigEditRequest(card!.id, true);
    expect(tauri.agentConfigEditRespond).toHaveBeenCalledWith(
      "conv-1",
      "claude-code",
      true,
      ["env", "model"],
    );
  });

  // round-2 review Important-1:两个 agent 同时孤儿(messages 一次性
  // 清空)。旧实现对账循环带 st 快照迭代,嵌套对账补过的条目会被外层
  // 误判仍为孤儿 → 重复卡 + 野条目。修复:每次对账只补一张卡就返回,
  // 嵌套调用拿最新 state 依次处理其余孤儿。
  it("两个 agent 同时孤儿:重置后各补恰好一张卡,map 跟踪存活 msgId", async () => {
    await handleConfigEditRequest(EVT);
    await handleConfigEditRequest({ ...EVT, agent_id: "kimi-code" });
    useStore.setState({ messages: [] });
    const cards = useStore.getState().messages.filter((m) => m.configEditRequest);
    expect(cards).toHaveLength(2);
    expect(cards.map((c) => c.configEditRequest?.agent_id).sort()).toEqual([
      "claude-code",
      "kimi-code",
    ]);
    expect(cards.every((c) => c.configEditRequest?.status === "pending")).toBe(
      true,
    );
    // map 跟踪的是补发后存活的 msgId:两张卡都能正常 respond
    for (const card of cards) {
      await respondConfigEditRequest(card.id, false);
    }
    expect(tauri.agentConfigEditRespond).toHaveBeenCalledWith(
      "conv-1",
      "claude-code",
      false,
      ["env", "model"],
    );
    expect(tauri.agentConfigEditRespond).toHaveBeenCalledWith(
      "conv-1",
      "kimi-code",
      false,
      ["env", "model"],
    );
  });

  it("capMessages 淘汰 pending 卡片后自动重发", async () => {
    await handleConfigEditRequest(EVT);
    const st = useStore.getState();
    for (let i = 0; i < 1001; i++) {
      st.pushMessage({ role: "user", content: `m${i}` });
    }
    const cards = useStore.getState().messages.filter((m) => m.configEditRequest);
    expect(cards).toHaveLength(1);
    expect(cards[0]!.configEditRequest?.status).toBe("pending");
    await respondConfigEditRequest(cards[0]!.id, false);
    expect(tauri.agentConfigEditRespond).toHaveBeenCalledWith(
      "conv-1",
      "claude-code",
      false,
      ["env", "model"],
    );
  });

  // 2026-10-24 review(阻塞):config-edit 立即补发未清除同键旧 deferred,
  // 会重复补发 —— 同一 (conversation_id, agent_id) 已有 deferred,而新授权
  // 卡在**非 streaming** 时立即 fireConfigEditResume,旧条目仍留在表里;
  // 新回合结束沿会再次 flush,凭空多出第二个重试 host 回合。修法:立即
  // fire 前先删同 key 的旧登记(与 controlGrants 的 dropDeferredResume 同款)。
  it("已有 deferred 残留 + 新卡立即批准:回合结束沿不再重复补发(runAgent 只调用一次)", async () => {
    vi.spyOn(toast, "info").mockImplementation(() => {});
    // ① 造现场:回合在跑时批准 → 登记 deferred;回合结束沿 flush 撞 busy →
    //    重试链把条目留在表里,而 streaming 已回 false(真实场景:同会话
    //    另一回合先起跑 / IM 回合在途让位)。
    useStore.getState().setLLMStreaming(true);
    await handleConfigEditRequest(EVT);
    await respondConfigEditRequest(firstCard()!.id, true); // 登记 deferred
    runAgentMock.mockResolvedValueOnce("busy");
    useStore.getState().setLLMStreaming(false); // 回合结束沿 → flush → busy
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1), {
      timeout: 5_000,
    });
    await new Promise((r) => setTimeout(r, 0)); // 让 busy 的重登记落地
    expect(__deferredResumesForTests()).toHaveLength(1); // 残留登记在场

    // ② 新卡到达(同 conv+agent)且此刻**不在流式** → 立即补发。
    runAgentMock.mockClear();
    runAgentMock.mockResolvedValue("started");
    await handleConfigEditRequest({ ...EVT, path: "/home/u/.claude/new.json" });
    await respondConfigEditRequest(lastCard()!.id, true);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1), {
      timeout: 5_000,
    });

    // ③ 下一个回合结束沿:不得再补一次(修复前残留登记会在这里再补一发,
    //    runAgent 变成 2 次 —— 凭空多一轮「请重试修改配置」)。
    useStore.getState().setLLMStreaming(true);
    useStore.getState().setLLMStreaming(false);
    await new Promise((r) => setTimeout(r, 50));
    expect(runAgentMock).toHaveBeenCalledTimes(1);
    // 结构性同义:旧登记已被清掉(修法核心),表里不再有同键条目。
    expect(__deferredResumesForTests()).toHaveLength(0);
  });

  // 同款修法的 busy 分支:立即补发撞 busy → 按既有逻辑重新登记。旧登记
  // 必须已被替换(否则 onlyIfAbsent 跳过 → 既不承诺也不兑现,还留着旧锚点)。
  it("立即补发撞 busy:旧登记被本次的新登记替换 + 给「回合结束后自动继续」可见提示", async () => {
    const infoSpy = vi.spyOn(toast, "info").mockImplementation(() => {});
    // 造现场:同 (conv, agent) 已有 deferred 残留(同上一用例的 ①)。
    useStore.getState().setLLMStreaming(true);
    await handleConfigEditRequest(EVT);
    await respondConfigEditRequest(firstCard()!.id, true);
    runAgentMock.mockResolvedValueOnce("busy");
    useStore.getState().setLLMStreaming(false);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1), {
      timeout: 5_000,
    });
    await new Promise((r) => setTimeout(r, 0));
    expect(__deferredResumesForTests()[0]!.busyRetries).toBe(1); // 旧登记在 busy 重试链上
    infoSpy.mockClear();

    // 新卡批准 → 立即补发撞 busy → 重新登记(旧登记此时已不存在)。
    runAgentMock.mockClear();
    runAgentMock.mockResolvedValue("busy");
    await handleConfigEditRequest({ ...EVT, path: "/home/u/.claude/new.json" });
    await respondConfigEditRequest(lastCard()!.id, true);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1), {
      timeout: 5_000,
    });
    await new Promise((r) => setTimeout(r, 0));

    const snaps = __deferredResumesForTests();
    expect(snaps).toHaveLength(1);
    // 新登记替换旧登记:重试计数归零、路径锚到新卡(旧登记是 busyRetries=1)。
    expect(snaps[0]!.busyRetries).toBe(0);
    expect(snaps[0]!.path).toBe("/home/u/.claude/new.json");
    // 用户有可见提示:登记成功才承诺「回合结束后会自动让 AI 继续」。
    expect(infoSpy).toHaveBeenCalledWith(
      "已允许修改配置,当前回合结束后会自动让 AI 继续",
    );
    expect(infoSpy).not.toHaveBeenCalledWith("已排队,等待当前回合结束");
  });

  it.each(["busy", "failed", "stale"])("deferred fire 返回 %s 前拒绝新卡:旧回调不得重新登记", async (outcome) => {
    vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setLLMStreaming(true);
    await handleConfigEditRequest(EVT);
    await respondConfigEditRequest(firstCard()!.id, true);
    let resolveBusy!: (outcome: string) => void;
    runAgentMock.mockImplementationOnce(
      () =>
        new Promise<string>((resolve) => {
          resolveBusy = resolve;
        }),
    );
    useStore.getState().setLLMStreaming(false);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));

    await handleConfigEditRequest(EVT);
    await respondConfigEditRequest(lastCard()!.id, false);
    toastWarningMock.mockClear();
    resolveBusy(outcome);
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(toastWarningMock).not.toHaveBeenCalled();

    expect(__deferredResumesForTests()).toHaveLength(0);
  });

  it.each(["busy", "failed", "stale"])("立即 fire 返回 %s 前拒绝新卡:旧回调不得重新登记", async (outcome) => {
    vi.spyOn(toast, "info").mockImplementation(() => {});
    await handleConfigEditRequest(EVT);
    let resolveBusy!: (outcome: string) => void;
    runAgentMock.mockImplementationOnce(
      () =>
        new Promise<string>((resolve) => {
          resolveBusy = resolve;
        }),
    );
    await respondConfigEditRequest(firstCard()!.id, true);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));

    await handleConfigEditRequest(EVT);
    await respondConfigEditRequest(lastCard()!.id, false);
    toastWarningMock.mockClear();
    resolveBusy(outcome);
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(toastWarningMock).not.toHaveBeenCalled();

    expect(__deferredResumesForTests()).toHaveLength(0);
  });

  it("存在有效全局远端绑定时配置编辑续跑显式传 agentTargetOverride: null 并保留远端绑定与切换便签（[B3]）", async () => {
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
    runAgentMock.mockResolvedValueOnce("started");
    await handleConfigEditRequest(EVT);
    await respondConfigEditRequest(firstCard()!.id, true);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    expect(runAgentMock).toHaveBeenCalledWith(
      expect.objectContaining({
        messageKind: "host",
        agentTargetOverride: null,
      }),
    );
    expect(useStore.getState().agentTarget).toEqual(remoteBinding);
    expect(useStore.getState().pendingAgentTargetNote).toBe("保留切换便签");
  });
});
