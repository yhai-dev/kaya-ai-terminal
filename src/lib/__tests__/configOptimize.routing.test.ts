// 2026-10-24 review R1 + 阻塞项 1:设置页 inline 分析回合的提案**任何时候
// 都不进 Chat 可见消息流**。
//
// 背景:inline 回合(设置页「优化配置」)的回合消息全部打 `hiddenInChat`,
// 不上 Chat 屏。提案事件同样必须归位设置页 —— 但它可能**晚于**
// chat_finished 到达(动态分发 / 事件队列滞后):那时 listener 已无在途
// 回合可凭,提案若被当成「聊天入口提案」就会带着「非 inline」的身份混进
// Chat 面板(设置页分析回合的产物出现在聊天里)。
//
// 归属判据(2026-10-24,单一判据):**这条提案是哪个回合产出的?**
// listener 为每个桌面回合登记一条「回合窗口」{会话, 起始时刻, 是不是
// inline 回合, 那次尝试的 id};提案事件自带 Rust 侧的发射时刻 `ts`
// (epoch 毫秒,同机同钟)—— 回合串行,产出它的回合必然是「起始时刻 ≤ ts
// 的最后一个回合窗口」。于是「inline A 结束后又起了普通回合 / inline B,
// A 的提案才到」也能精确归位。
//
// 本文件把 listener 与 configOptimize 串起来跑(两边都是真实实现,只把
// hostTurn 的发车闸桩掉),锁住「迟到提案」的归位与「聊天入口提案」的可见。
import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { useStore } from "../store";
import {
  registerLlmEventListener,
  setTurnContext,
  releaseTurnContext,
  clearTurnContext,
  abandonFailedTurnWindow,
  attributeProposalTurn,
} from "../llmEventListener";
import { sendLlmEvent } from "../../test/setup";
import { analyzeAgentConfig, __resetConfigOptimizeForTests } from "../configOptimize";

const fireHostTurnGuardedMock = vi.hoisted(() => vi.fn());
vi.mock("../hostTurn", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../hostTurn")>();
  return { ...orig, fireHostTurnGuarded: fireHostTurnGuardedMock };
});

const PROPOSAL = {
  kind: "agent_config_optimize_proposed",
  conversation_id: "conv-1",
  proposal_id: "p_late",
  agent_id: "kimi-code",
  path: "/home/u/.kimi-code/config.toml",
  items: [
    {
      key_path: "loop_control.reserved_context_size",
      current: 50000,
      proposed: 80000,
      grade: "doc",
      reason: "官方推荐",
      source_kind: "doc",
      source_ref: "docs/agents/kimi-code/config-files.md",
      group: "actionable",
    },
  ],
};

/** 全部提案卡(含隐藏的)。 */
function proposalCards() {
  return useStore.getState().messages.filter((m) => m.configOptimizeProposal);
}

/** Chat **可见**流里的提案卡(必须是 0 —— I1)。 */
function visibleProposalCards() {
  return useStore
    .getState()
    .messages.filter((m) => m.configOptimizeProposal && !m.hiddenInChat);
}

describe("configOptimize 路由 — listener ↔ 状态机(2026-10-24 R1)", () => {
  let unlisten: (() => void) | null = null;
  let attemptIds: string[] = [];

  beforeEach(() => {
    attemptIds = [];
    fireHostTurnGuardedMock.mockReset().mockResolvedValue("started");
    // 册内尝试(inlineRuns)是模块级状态:不重置的话上一个用例残留的
    // active run 会让兜底分支把本用例的聊天入口提案误判成 inline 产物
    // (册内记录跨用例串台)。
    __resetConfigOptimizeForTests();
    useStore.setState({
      messages: [],
      currentConversationId: "conv-1",
      configOptimizeInline: {},
    });
    vi.spyOn(crypto, "randomUUID").mockImplementation(() => {
      const id = `attempt-${attemptIds.length}`;
      attemptIds.push(id);
      return id as ReturnType<typeof crypto.randomUUID>;
    });
  });

  afterEach(async () => {
    unlisten?.();
    unlisten = null;
    vi.restoreAllMocks();
  });

  it("chat_finished 先到、提案后到 → 提案仍归位设置页(hiddenInChat),不进 Chat 可见流", async () => {
    unlisten = await registerLlmEventListener();
    // 发起一次设置页 inline 分析(登记 attemptId 与在途相位)。
    await analyzeAgentConfig("kimi-code", "settings");
    const attemptId = attemptIds[0];
    expect(useStore.getState().configOptimizeInline["kimi-code"]?.phase).toBe(
      "analyzing",
    );
    // listener 侧:inline 回合建会话(attemptId 与状态机一致)。
    setTurnContext("cs_inline", "conv-1", Date.now(), "kimi-code", attemptId);

    // 回合收尾 —— currentTurn 被清(listener 此刻已无在途回合可凭)。
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "stop",
      error: null,
      ts: 100,
    });
    await new Promise((r) => setTimeout(r, 10));

    // 提案事件**后到**(动态分发滞后)。
    sendLlmEvent(PROPOSAL);
    await vi.waitFor(() => expect(proposalCards()).toHaveLength(1));

    const card = proposalCards()[0];
    // 归位设置页:origin=settings + hiddenInChat。
    expect(card.configOptimizeProposal?.origin).toBe("settings");
    expect(card.hiddenInChat).toBe(true);
    // Chat 可见流里没有这条提案(核心不变量)。
    expect(visibleProposalCards()).toHaveLength(0);
    // attemptId 全程一致:configOptimize 册内登记的 id 与 listener 回合
    // 携带的 id 是同一个 —— 否则这里按 id 找册内记录会落空,相位会停在
    // no_suggestions(证明 attemptId 一致)。
    expect(
      useStore.getState().configOptimizeInline["kimi-code"]?.phase ?? null,
    ).toBeNull();
  });

  it("新一轮普通(聊天)回合开始 → 上一轮 inline 身份作废,聊天入口提案照旧进 Chat 流", async () => {
    unlisten = await registerLlmEventListener();
    await analyzeAgentConfig("kimi-code", "settings");
    const attemptId = attemptIds[0];
    setTurnContext("cs_inline", "conv-1", Date.now(), "kimi-code", attemptId);
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "stop",
      error: null,
      ts: 100,
    });
    await new Promise((r) => setTimeout(r, 10));

    // 用户在 Chat 里另起一轮(非 inline)—— 上一轮的 inline 身份作废。
    setTurnContext("cs_chat", "conv-1", Date.now());
    sendLlmEvent({ ...PROPOSAL, proposal_id: "p_chat" });
    await vi.waitFor(() => expect(proposalCards()).toHaveLength(1));

    const card = proposalCards()[0];
    // 聊天入口的提案照旧在消息流上屏(不被上一轮的 inline 身份吞掉)。
    expect(card.configOptimizeProposal?.origin).toBeUndefined();
    expect(card.hiddenInChat).toBeUndefined();
  });

  // ─── 阻塞项 1(reviewer 点名要的两条回归)──────────────────────────
  it("阻塞1:inline A 结束后开始**普通回合**,随后 A 的提案才到 → 仍归位设置页,绝不进 Chat 可见流", async () => {
    unlisten = await registerLlmEventListener();
    await analyzeAgentConfig("kimi-code", "settings");
    const attemptIdA = attemptIds[0];
    const t0 = Date.now();
    // A 的回合(设置页 inline)。
    setTurnContext("cs_inlineA", "conv-1", t0, "kimi-code", attemptIdA);
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "stop",
      error: null,
      ts: t0 + 100,
    });
    await new Promise((r) => setTimeout(r, 10));

    // 用户在 Chat 里另起一轮普通回合(t0+5000 才开始)。
    setTurnContext("cs_chat", "conv-1", t0 + 5000);

    // A 的提案**迟到** —— 但它的发射时刻(ts)落在 A 的回合窗口内。
    sendLlmEvent({ ...PROPOSAL, proposal_id: "p_A_after_chat", ts: t0 + 1000 });
    await vi.waitFor(() => expect(proposalCards()).toHaveLength(1));

    const card = proposalCards()[0];
    // I1:inline 产物任何时候都不进 Chat 可见流。
    expect(visibleProposalCards()).toHaveLength(0);
    expect(card.hiddenInChat).toBe(true);
    expect(card.configOptimizeProposal?.origin).toBe("settings");
    // 「设置页可见」:设置页卡片的 selector = origin=settings + agentId
    // 匹配 + 会话匹配(过滤依据 = 最近一次 inline 分析的会话)。
    expect(card.configOptimizeProposal?.agentId).toBe("kimi-code");
    expect(
      useStore.getState().configOptimizeInline["kimi-code"]?.conversationId,
    ).toBe(card.configOptimizeProposal?.conversationId);
  });

  it("阻塞1:inline A 结束后开始**inline B**,随后 A 的提案才到 → 仍归位设置页,绝不进 Chat 可见流", async () => {
    unlisten = await registerLlmEventListener();
    await analyzeAgentConfig("kimi-code", "settings");
    const attemptIdA = attemptIds[0];
    const t0 = Date.now();
    setTurnContext("cs_inlineA", "conv-1", t0, "kimi-code", attemptIdA);
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "stop",
      error: null,
      ts: t0 + 100,
    });
    await new Promise((r) => setTimeout(r, 10));

    // 用户又点了一次「优化配置」→ inline B(另一次尝试,另铸 attemptId)。
    await analyzeAgentConfig("kimi-code", "settings");
    const attemptIdB = attemptIds[1];
    expect(attemptIdB).not.toBe(attemptIdA);
    setTurnContext("cs_inlineB", "conv-1", t0 + 5000, "kimi-code", attemptIdB);

    // A 的提案迟到(ts 落在 A 的窗口内,B 的窗口还没开)。
    sendLlmEvent({ ...PROPOSAL, proposal_id: "p_A_after_B", ts: t0 + 1000 });
    await vi.waitFor(() => expect(proposalCards()).toHaveLength(1));

    const card = proposalCards()[0];
    // I1:inline 产物任何时候都不进 Chat 可见流。
    expect(visibleProposalCards()).toHaveLength(0);
    expect(card.hiddenInChat).toBe(true);
    expect(card.configOptimizeProposal?.origin).toBe("settings");
    // 「设置页可见」:设置页卡片的 selector = origin=settings + agentId
    // 匹配 + 会话匹配。
    expect(card.configOptimizeProposal?.agentId).toBe("kimi-code");
    expect(
      useStore.getState().configOptimizeInline["kimi-code"]?.conversationId,
    ).toBe(card.configOptimizeProposal?.conversationId);
    // A 的提案不得终结 B 的分析(相位仍属 B)。
    expect(useStore.getState().configOptimizeInline["kimi-code"]?.phase).toBe(
      "analyzing",
    );
    expect(
      useStore.getState().configOptimizeInline["kimi-code"]?.attemptId,
    ).toBe(attemptIdB);
  });

  it("I2:聊天入口的提案晚于自己的 chat_finished 到达 → 必须 Chat 可见(不得被吞进设置页)", async () => {
    unlisten = await registerLlmEventListener();
    const t0 = Date.now();
    // 一个普通(聊天)回合。
    setTurnContext("cs_chat", "conv-1", t0);
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "stop",
      error: null,
      ts: t0 + 100,
    });
    await new Promise((r) => setTimeout(r, 10));

    // 聊天回合的提案迟到(ts 落在该回合窗口内)。
    sendLlmEvent({ ...PROPOSAL, proposal_id: "p_chat_late", ts: t0 + 50 });
    await vi.waitFor(() => expect(proposalCards()).toHaveLength(1));

    const card = proposalCards()[0];
    // I2:聊天入口的提案必须可见 —— 不带 hiddenInChat、不带 origin。
    expect(card.hiddenInChat).toBeUndefined();
    expect(card.configOptimizeProposal?.origin).toBeUndefined();
    expect(visibleProposalCards()).toHaveLength(1);
  });

  it("I2:设置页那次分析「跑完但没有建议」之后,聊天入口的提案仍必须可见", async () => {
    unlisten = await registerLlmEventListener();
    // 设置页分析跑完但**没有建议**(终态:state=finished、proposed=false)——
    // 册内记录仍在。这正是旧兜底判据(「还没产出过提案 ⇒ 归位设置页」)
    // 把聊天入口提案静默吞掉的场景。
    await analyzeAgentConfig("kimi-code", "settings");
    const attemptId = attemptIds[0];
    const t0 = Date.now();
    setTurnContext("cs_inline", "conv-1", t0, "kimi-code", attemptId);
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "stop",
      error: null,
      ts: t0 + 100,
    });
    await new Promise((r) => setTimeout(r, 10));

    // 用户在同一会话用聊天入口让 AI 分析 → 提案迟到。
    setTurnContext("cs_chat", "conv-1", t0 + 5000);
    sendLlmEvent({ ...PROPOSAL, proposal_id: "p_chat_after_settings", ts: t0 + 5100 });
    await vi.waitFor(() => expect(proposalCards()).toHaveLength(1));

    const card = proposalCards()[0];
    expect(card.hiddenInChat).toBeUndefined();
    expect(card.configOptimizeProposal?.origin).toBeUndefined();
    expect(visibleProposalCards()).toHaveLength(1);
  });

  // ─── review 轮2 阻塞项:未成功启动的 inline 回合污染提案归属 ──────────
  //
  // inline 回合的窗口在 setTurnContext 时就登记,但 llm_chat 可能在 Rust
  // 注册点被拒(host_turn_skipped / entitlement / 参数校验失败)—— 回合
  // **从未真正开始**,不可能产出任何提案。可窗口还在,于是同会话后续的
  // IM / 聊天提案会被误判成「那次 inline 回合的产物」→ 归位设置页 +
  // hiddenInChat → 提案从 Chat 消失(违反 I2)。
  it("轮2阻塞项:inline 回合启动被拒(host_turn_skipped)→ 同会话 IM 提案必须 Chat 可见", async () => {
    unlisten = await registerLlmEventListener();
    // 设置页点「优化配置」→ 册内登记 run;同时模拟 runAgent 侧的真实链路:
    // 登记 inline 回合窗口 → llm_chat 被 Rust 注册点拒 → release(回合从未开始)。
    fireHostTurnGuardedMock.mockImplementation(async () => {
      setTurnContext("cs_inline", "conv-1", Date.now(), "kimi-code", attemptIds[0]);
      releaseTurnContext("conv-1");
      return "busy";
    });
    await analyzeAgentConfig("kimi-code", "settings");
    // 册内 run 随 outcome="busy" 移除(回合没发出去)。

    // 同会话的 IM 回合产出提案(聊天入口 → 必须可见)。
    sendLlmEvent({
      ...PROPOSAL,
      proposal_id: "p_im_after_failed_inline",
      ts: Date.now(),
    });
    await vi.waitFor(() => expect(proposalCards()).toHaveLength(1));

    const card = proposalCards()[0];
    expect(card.hiddenInChat).toBeUndefined();
    expect(card.configOptimizeProposal?.origin).toBeUndefined();
    expect(visibleProposalCards()).toHaveLength(1);
  });

  it("轮2阻塞项:inline 回合被用户中止(clearTurnContext)→ 窗口不得作废,迟到提案仍归位设置页", async () => {
    unlisten = await registerLlmEventListener();
    await analyzeAgentConfig("kimi-code", "settings");
    const attemptId = attemptIds[0];
    const t0 = Date.now();
    setTurnContext("cs_inline", "conv-1", t0, "kimi-code", attemptId);
    // 用户 ⏹ 中止 → clearTurnContext(窗口**保留**:该回合的迟到提案仍需
    // 归位到它 —— 不得因为「回合没跑完」就一律作废)。
    clearTurnContext();
    // 用户随后在 Chat 另起一轮(新回合解除 drop 闸;起始时刻晚于下面的
    // 提案发射时刻,故归属仍落在已中止的那次 inline 回合上)。
    setTurnContext("cs_chat", "conv-1", t0 + 5000);

    sendLlmEvent({ ...PROPOSAL, proposal_id: "p_after_abort", ts: t0 + 100 });
    await vi.waitFor(() => expect(proposalCards()).toHaveLength(1));

    const card = proposalCards()[0];
    expect(card.hiddenInChat).toBe(true);
    expect(card.configOptimizeProposal?.origin).toBe("settings");
    expect(visibleProposalCards()).toHaveLength(0);
  });

  it("轮2阻塞项:中止回合 + 新回合接管 → 「启动失败」路径不得废弃中止回合的窗口", async () => {
    unlisten = await registerLlmEventListener();
    await analyzeAgentConfig("kimi-code", "settings");
    const attemptId = attemptIds[0];
    const t0 = Date.now();
    const inlineTurnId = setTurnContext(
      "cs_inline",
      "conv-1",
      t0,
      "kimi-code",
      attemptId,
    );
    // 用户 ⏹ 中止该回合(窗口保留 + 打 aborted 标记)。
    clearTurnContext();
    // 用户随后又发了一条消息 → 新回合接管(currentTurn 已属新回合)。
    setTurnContext("cs_chat", "conv-1", t0 + 100);
    // 被中止那一跳的 invoke 这时才 reject → 「启动失败」路径来废弃窗口。
    // 判据必须靠显式 aborted 标记:靠「currentTurn 为空」反推会误伤
    // (中止与新回合接管可同时发生)。
    abandonFailedTurnWindow(inlineTurnId);
    // 被中止回合的迟到提案仍须归位设置页(I1),不得漏进 Chat 屏。
    sendLlmEvent({ ...PROPOSAL, proposal_id: "p_abort_then_new", ts: t0 + 50 });
    await vi.waitFor(() => expect(proposalCards()).toHaveLength(1));

    const card = proposalCards()[0];
    expect(card.hiddenInChat).toBe(true);
    expect(card.configOptimizeProposal?.origin).toBe("settings");
    expect(visibleProposalCards()).toHaveLength(0);
  });

  it("同毫秒窗口:inline 与 chat 起始时刻相同 → 取后者(chat),提案必须可见", async () => {
    unlisten = await registerLlmEventListener();
    const t = Date.now();
    // 两个窗口同毫秒登记(inline 在前、chat 在后)。
    setTurnContext("cs_inline", "conv-1", t, "kimi-code", "attempt-same-ms");
    setTurnContext("cs_chat", "conv-1", t);
    // 提案的 ts 落在这一毫秒里。
    sendLlmEvent({ ...PROPOSAL, proposal_id: "p_same_ms", ts: t });
    await vi.waitFor(() => expect(proposalCards()).toHaveLength(1));

    const card = proposalCards()[0];
    // 回合串行 → 同毫秒时**后**开始的那次才是产出方(此处 = chat 回合)。
    expect(card.hiddenInChat).toBeUndefined();
    expect(card.configOptimizeProposal?.origin).toBeUndefined();
    expect(visibleProposalCards()).toHaveLength(1);
  });

  // ─── review 轮3 阻塞项 1:提案事件携带权威的回合来源 ──────────────────
  //
  // IM / peer 回合在桌面侧**没有回合窗口**(它们不经过 runAgent),而桌面
  // 会话与 IM 渠道**共享同一个 conversation id**(镜像绑定把 IM chat
  // 绑到桌面会话)—— 于是同一会话里可能同时有设置页 inline 回合与 IM
  // 渠道回合。只靠「回合窗口 + 事件 ts」推断归属时,两者无法区分:
  // inline 的提案可能被判成 IM 的(从 Chat 消失,违反 I2),IM 的也可能
  // 被判成 inline 的(漏进 Chat 屏,违反 I1)。
  //
  // 修法:**提案事件自带产出它的回合来源**(Rust 侧由建工具表的一方钉
  // 死,权威)—— 非桌面的来源一律判为聊天入口(可见);桌面来源仍走回合
  // 窗口归属(迟到提案照样精确归位设置页)。
  it("轮3阻塞项1:成功 inline 回合之后,同会话的 IM 提案必须 Chat 可见", async () => {
    unlisten = await registerLlmEventListener();
    await analyzeAgentConfig("kimi-code", "settings");
    const attemptId = attemptIds[0];
    const t0 = Date.now();
    setTurnContext("cs_inline", "conv-1", t0, "kimi-code", attemptId);
    // inline 回合成功收尾。
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "stop",
      error: null,
      ts: t0 + 100,
    });
    await new Promise((r) => setTimeout(r, 10));

    // 同会话的 IM 回合产出的提案(Rust 侧带权威来源标记 turn_origin="im"
    // —— 桌面会话与 IM 渠道共享 conversation id,归属不能靠时间序推断)。
    sendLlmEvent({
      ...PROPOSAL,
      proposal_id: "p_im_after_inline",
      turn_origin: "im",
      ts: t0 + 600,
    });
    await vi.waitFor(() => expect(proposalCards()).toHaveLength(1));

    const card = proposalCards()[0];
    expect(card.hiddenInChat).toBeUndefined();
    expect(card.configOptimizeProposal?.origin).toBeUndefined();
    expect(visibleProposalCards()).toHaveLength(1);
  });

  it("轮3阻塞项1:被中止的 inline 回合之后,同会话的 IM 提案必须 Chat 可见", async () => {
    unlisten = await registerLlmEventListener();
    await analyzeAgentConfig("kimi-code", "settings");
    const attemptId = attemptIds[0];
    const t0 = Date.now();
    setTurnContext("cs_inline", "conv-1", t0, "kimi-code", attemptId);
    // 用户 ⏹ 中止 inline 回合(窗口保留:它自己的迟到提案仍须归位设置页)。
    clearTurnContext();

    // 同会话的 IM 回合产出提案(权威来源标记 turn_origin="im")。
    sendLlmEvent({
      ...PROPOSAL,
      proposal_id: "p_im_after_abort",
      turn_origin: "im",
      ts: t0 + 600,
    });
    await vi.waitFor(() => expect(proposalCards()).toHaveLength(1));
    expect(proposalCards()[0].hiddenInChat).toBeUndefined();
    expect(visibleProposalCards()).toHaveLength(1);

    // 中止的 inline 回合**自己**的迟到提案(ts 早于 IM 提交)仍须归位
    // 设置页(I1)—— 两条不变量同时成立。
    sendLlmEvent({
      ...PROPOSAL,
      proposal_id: "p_inline_late_after_abort",
      ts: t0 + 100,
    });
    await vi.waitFor(() => expect(proposalCards()).toHaveLength(2));
    const inlineCard = proposalCards().find(
      (m) => m.configOptimizeProposal?.proposalId === "p_inline_late_after_abort",
    );
    expect(inlineCard?.hiddenInChat).toBe(true);
    expect(inlineCard?.configOptimizeProposal?.origin).toBe("settings");
    expect(visibleProposalCards()).toHaveLength(1);
  });

  it("轮3阻塞项1:peer 回合的提案同样必须 Chat 可见", async () => {
    unlisten = await registerLlmEventListener();
    await analyzeAgentConfig("kimi-code", "settings");
    const attemptId = attemptIds[0];
    const t0 = Date.now();
    setTurnContext("cs_inline", "conv-1", t0, "kimi-code", attemptId);
    sendLlmEvent({
      kind: "chat_finished",
      conversation_id: "conv-1",
      finish_reason: "stop",
      error: null,
      ts: t0 + 100,
    });
    await new Promise((r) => setTimeout(r, 10));

    sendLlmEvent({
      ...PROPOSAL,
      proposal_id: "p_peer_after_inline",
      turn_origin: "peer",
      ts: t0 + 600,
    });
    await vi.waitFor(() => expect(proposalCards()).toHaveLength(1));
    expect(proposalCards()[0].hiddenInChat).toBeUndefined();
    expect(visibleProposalCards()).toHaveLength(1);
  });

  // I1 的对称面:IM 回合的提案可见**不得**把 inline 回合自己的提案挤成
  // 聊天入口。两条提案的来源标记各自说话 —— 不靠时间序(谁先谁后)。
  it("轮3阻塞项1:IM 提案可见的同时,inline 回合自己的迟到提案仍归位设置页", async () => {
    unlisten = await registerLlmEventListener();
    await analyzeAgentConfig("kimi-code", "settings");
    const attemptId = attemptIds[0];
    const t0 = Date.now();
    setTurnContext("cs_inline", "conv-1", t0, "kimi-code", attemptId);

    // IM 回合的提案(可见)。
    sendLlmEvent({
      ...PROPOSAL,
      proposal_id: "p_im_first",
      turn_origin: "im",
      ts: t0 + 100,
    });
    await vi.waitFor(() => expect(proposalCards()).toHaveLength(1));

    // inline 回合自己的提案**更晚**到达(工具调用在 IM 回合开始后才完
    // 成)—— 仍须归位设置页(I1),不得因 IM 提案在先而被挤成聊天入口。
    sendLlmEvent({
      ...PROPOSAL,
      proposal_id: "p_inline_late",
      turn_origin: "desktop",
      ts: t0 + 900,
    });
    await vi.waitFor(() => expect(proposalCards()).toHaveLength(2));

    const imCard = proposalCards().find(
      (m) => m.configOptimizeProposal?.proposalId === "p_im_first",
    );
    const inlineCard = proposalCards().find(
      (m) => m.configOptimizeProposal?.proposalId === "p_inline_late",
    );
    expect(imCard?.hiddenInChat).toBeUndefined();
    expect(inlineCard?.hiddenInChat).toBe(true);
    expect(inlineCard?.configOptimizeProposal?.origin).toBe("settings");
    expect(visibleProposalCards()).toHaveLength(1);
  });

  // ─── review 轮4 阻塞项:被中止 inline 的迟到提案被后起的普通回合认领 ──
  //
  // 时序:inline 在 t0 被用户 ⏹ 中止 → 同会话在 t0+100 起一个普通回合 →
  // 被中止回合的工具调用仍跑完(工具忽略 abort_rx,agent loop 直接 await
  // 工具完成)→ 提案在 t0+200 才 emit,**晚于**新回合的起点。
  //
  // 只按「事件 ts 之前最后一个回合窗口」推断 → 落到新普通回合头上 →
  // inline 产物被当成聊天入口,漏进 Chat 屏(违反 I1)。修法:提案事件
  // 回传产出它的回合身份(`turn_id`),按身份精确归位。
  it("轮4阻塞项:inline 被中止 → 同会话起普通回合 → 旧 inline 提案迟到 → 仍归位设置页", async () => {
    unlisten = await registerLlmEventListener();
    await analyzeAgentConfig("kimi-code", "settings");
    const attemptId = attemptIds[0];
    const t0 = Date.now();
    const inlineTurnId = setTurnContext(
      "cs_inline",
      "conv-1",
      t0,
      "kimi-code",
      attemptId,
    );
    // 用户 ⏹ 中止 inline 回合(窗口**保留** —— 它的迟到提案仍须归位)。
    clearTurnContext();
    // 同会话随后起了普通回合(t0+100)。
    const chatTurnId = setTurnContext("cs_chat", "conv-1", t0 + 100);

    // 被中止回合的提案迟到(t0+200 > 新回合起点)—— 按**身份**归位回
    // 被中止的那次 inline 回合 → 设置页卡片,不进 Chat 可见流(I1)。
    sendLlmEvent({
      ...PROPOSAL,
      proposal_id: "p_inline_after_abort_and_chat",
      turn_origin: "desktop",
      turn_id: inlineTurnId,
      ts: t0 + 200,
    });
    await vi.waitFor(() => expect(proposalCards()).toHaveLength(1));

    const inlineCard = proposalCards()[0];
    expect(inlineCard.hiddenInChat).toBe(true);
    expect(inlineCard.configOptimizeProposal?.origin).toBe("settings");
    expect(visibleProposalCards()).toHaveLength(0);

    // 新普通回合自己的提案 → Chat 可见(I2)。
    sendLlmEvent({
      ...PROPOSAL,
      proposal_id: "p_chat_after_abort",
      turn_origin: "desktop",
      turn_id: chatTurnId,
      ts: t0 + 300,
    });
    await vi.waitFor(() => expect(proposalCards()).toHaveLength(2));
    const chatCard = proposalCards().find(
      (m) => m.configOptimizeProposal?.proposalId === "p_chat_after_abort",
    );
    expect(chatCard?.hiddenInChat).toBeUndefined();
    expect(visibleProposalCards()).toHaveLength(1);
  });

  // ─── review 轮3 阻塞项 2:普通回合不得废弃同毫秒 inline 回合的窗口 ────
  //
  // 「启动失败」路径此前按 `(会话, 起始时刻, attemptId?)` 定位窗口,而普通
  // 回合的 attemptId 恒 null(llm.ts 传 null)—— 判据退化成「同会话 +
  // 同起始毫秒」:同一毫秒里起的另一次 inline 回合的窗口被连带作废,它
  // 的迟到提案由此漏进 Chat 屏(违反 I1)。
  it("轮3阻塞项2:普通回合延迟失败,不得废弃同毫秒 inline 回合的窗口", async () => {
    unlisten = await registerLlmEventListener();
    await analyzeAgentConfig("kimi-code", "settings");
    const attemptId = attemptIds[0];
    const t = Date.now();
    // 普通回合 A 与 inline 回合 B 在**同一毫秒**起(abort 与新回合接管
    // 的竞态:⏹ 之后用户又发一条消息)。
    const turnIdA = setTurnContext("cs_chatA", "conv-1", t);
    const turnIdB = setTurnContext(
      "cs_inlineB",
      "conv-1",
      t,
      "kimi-code",
      attemptId,
    );
    expect(turnIdA).not.toBe(turnIdB);

    // A 的 invoke 这时才 reject → 「启动失败」路径按**自己**的回合身份
    // 作废窗口 —— 不得连带作废 B 的窗口。
    abandonFailedTurnWindow(turnIdA);

    // 窗口级断言(精确、不依赖兜底闸):B 的窗口仍可承载归属 —— 它的
    // 迟到提案仍须归位设置页(I1)。
    // 旧口径(会话 + 起始毫秒,attemptId 为 null 时不比对)会把 B 的窗口
    // 一并作废 → 这里返回 undefined → 归属只能落到兜底闸(册内在途
    // 尝试),归属不再精确。
    expect(attributeProposalTurn("conv-1", t)?.kind).toBe("inline");

    // 端到端:B 的迟到提案归位设置页,不得漏进 Chat 屏。
    sendLlmEvent({ ...PROPOSAL, proposal_id: "p_inlineB_after_A_fail", ts: t });
    await vi.waitFor(() => expect(proposalCards()).toHaveLength(1));

    const card = proposalCards()[0];
    expect(card.hiddenInChat).toBe(true);
    expect(card.configOptimizeProposal?.origin).toBe("settings");
    expect(visibleProposalCards()).toHaveLength(0);
  });
});
