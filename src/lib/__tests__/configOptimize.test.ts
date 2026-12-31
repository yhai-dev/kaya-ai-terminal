import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const grantMock = vi.hoisted(() => vi.fn());
const applyMock = vi.hoisted(() => vi.fn());
const rollbackMock = vi.hoisted(() => vi.fn());

vi.mock("../agents", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../agents")>();
  return {
    ...orig,
    agentConfigOptimizeGrant: grantMock,
    agentConfigApplyProposal: applyMock,
    agentConfigOptimizeRollback: rollbackMock,
  };
});

import {
  __resetConfigOptimizeForTests,
  applyConfigOptimize,
  CONFIRM_TIMEOUT_MS,
  dismissConfigOptimize,
  handleConfigOptimizeConfirmed,
  handleConfigOptimizeProposed,
  undoConfigOptimize,
} from "../configOptimize";
import { useStore } from "../store";

const EVT = {
  conversation_id: "conv-1",
  proposal_id: "p_ab12cd34",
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
    {
      key_path: "hooks",
      current: null,
      proposed: [],
      grade: "kaya",
      reason: "内置项",
      source_kind: "kaya_default",
      source_ref: "hooks",
      group: "manual",
      reject_reason: "denied_key",
    },
    {
      key_path: "telemetry",
      current: true,
      proposed: false,
      grade: "doc",
      reason: "主观",
      source_kind: "doc",
      source_ref: "docs/agents/kimi-code/config-files.md",
      group: "rejected",
      reject_reason: "not_writable",
    },
  ],
};

function firstCard() {
  return useStore.getState().messages.find((m) => m.configOptimizeProposal);
}

/**
 * 相位已清(2026-10-24 review R6)。
 *
 * 条目**保留**(phase = null),条目里的 conversationId 是设置页会话
 * 过滤的依据 —— 整条删掉后过滤退化成「不过滤」,跨会话会显示上一会话
 * 的卡。所以断言的是「没有生效中的相位」,不是「条目不存在」。
 */
function expectPhaseCleared(agentId: string) {
  const entry = useStore.getState().configOptimizeInline[agentId];
  expect(entry?.phase ?? null).toBeNull();
}

describe("configOptimize", () => {
  beforeEach(() => {
    __resetConfigOptimizeForTests();
    useStore.setState({ messages: [], currentConversationId: "conv-1" });
    grantMock.mockReset().mockResolvedValue(undefined);
    applyMock.mockReset().mockResolvedValue({
      proposal_id: "p_ab12cd34",
      agent_id: "kimi-code",
      path: "/home/u/.kimi-code/config.toml",
      outcomes: [
        {
          key_path: "loop_control.reserved_context_size",
          expected: 80000,
          actual: 80000,
          verdict: "verified",
        },
      ],
      verified: true,
      rolled_back: false,
      backup_path: "/home/u/.kimi-code/config.toml.bak",
      backup_hash: "abc123",
      awaiting_confirmation: [],
      undo_available: true,
    });
    rollbackMock.mockReset().mockResolvedValue(true);
  });
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("提案事件 → 追加一张 pending 建议卡(不写盘)", async () => {
    await handleConfigOptimizeProposed(EVT);
    const card = firstCard();
    expect(card?.configOptimizeProposal).toMatchObject({
      proposalId: "p_ab12cd34",
      agentId: "kimi-code",
      path: "/home/u/.kimi-code/config.toml",
      status: "pending",
    });
    expect(card?.configOptimizeProposal?.items).toHaveLength(3);
    expect(grantMock).not.toHaveBeenCalled();
    expect(applyMock).not.toHaveBeenCalled();
  });

  it("应用所选 → 先授权再应用,卡片翻 applied 并带验证报告", async () => {
    await handleConfigOptimizeProposed(EVT);
    const msgId = firstCard()!.id;
    await applyConfigOptimize(msgId, ["loop_control.reserved_context_size"]);
    expect(grantMock).toHaveBeenCalledWith("p_ab12cd34", [
      "loop_control.reserved_context_size",
    ]);
    expect(applyMock).toHaveBeenCalledWith("p_ab12cd34");
    const card = firstCard();
    expect(card?.configOptimizeProposal?.status).toBe("applied");
    expect(card?.configOptimizeProposal?.report?.verified).toBe(true);
    expect(card?.configOptimizeProposal?.report?.outcomes).toHaveLength(1);
  });

  it("没勾选任何项 → 不发授权", async () => {
    await handleConfigOptimizeProposed(EVT);
    const msgId = firstCard()!.id;
    await applyConfigOptimize(msgId, []);
    expect(grantMock).not.toHaveBeenCalled();
    expect(applyMock).not.toHaveBeenCalled();
  });

  it("待生效确认截止时刻取自壳层回带(不再自带一份 5 分钟硬编码)", async () => {
    // 2026-10-22 台账 #122:ApplyReport 回带 confirm_deadline(epoch 毫秒),
    // 卡片用它排「未确认」到期 —— 与壳层写入 store 的截止时刻同源。
    const shellDeadline = Date.UTC(2026, 9, 24, 12, 0, 0);
    applyMock.mockResolvedValue({
      proposal_id: "p_ab12cd34",
      agent_id: "kimi-code",
      path: "/home/u/.kimi-code/config.toml",
      outcomes: [
        {
          key_path: "thinking.effort",
          expected: "high",
          actual: "high",
          verdict: "verified",
        },
      ],
      verified: true,
      rolled_back: false,
      backup_path: "/home/u/.kimi-code/config.toml.bak",
      backup_hash: "abc123",
      awaiting_confirmation: ["thinking.effort"],
      confirm_deadline: shellDeadline,
      undo_available: true,
    });
    await handleConfigOptimizeProposed(EVT);
    const msgId = firstCard()!.id;
    await applyConfigOptimize(msgId, ["loop_control.reserved_context_size"]);
    expect(firstCard()?.configOptimizeProposal?.confirmDeadline).toBe(shellDeadline);
  });

  it("壳层未回带 confirm_deadline(旧版)→ 回退本地 5 分钟常量", async () => {
    applyMock.mockResolvedValue({
      proposal_id: "p_ab12cd34",
      agent_id: "kimi-code",
      path: "/home/u/.kimi-code/config.toml",
      outcomes: [
        {
          key_path: "thinking.effort",
          expected: "high",
          actual: "high",
          verdict: "verified",
        },
      ],
      verified: true,
      rolled_back: false,
      backup_path: "/home/u/.kimi-code/config.toml.bak",
      backup_hash: "abc123",
      awaiting_confirmation: ["thinking.effort"],
      undo_available: true,
    });
    await handleConfigOptimizeProposed(EVT);
    const msgId = firstCard()!.id;
    const before = Date.now();
    await applyConfigOptimize(msgId, ["loop_control.reserved_context_size"]);
    const deadline = firstCard()?.configOptimizeProposal?.confirmDeadline;
    expect(deadline).toBeGreaterThanOrEqual(before + CONFIRM_TIMEOUT_MS);
    expect(deadline).toBeLessThanOrEqual(Date.now() + CONFIRM_TIMEOUT_MS);
  });

  it("无待确认键 → 不设截止时刻", async () => {
    await handleConfigOptimizeProposed(EVT);
    const msgId = firstCard()!.id;
    await applyConfigOptimize(msgId, ["loop_control.reserved_context_size"]);
    expect(firstCard()?.configOptimizeProposal?.confirmDeadline).toBeUndefined();
  });

  it("校验失败自动回滚 → 卡片翻 rolled_back", async () => {
    applyMock.mockResolvedValue({
      proposal_id: "p_ab12cd34",
      agent_id: "kimi-code",
      path: "/home/u/.kimi-code/config.toml",
      outcomes: [
        {
          key_path: "loop_control.reserved_context_size",
          expected: 80000,
          actual: 50000,
          verdict: "mismatch",
        },
      ],
      verified: false,
      rolled_back: true,
      backup_path: "/home/u/.kimi-code/config.toml.bak",
      backup_hash: "abc123",
      awaiting_confirmation: [],
      undo_available: true,
    });
    await handleConfigOptimizeProposed(EVT);
    const msgId = firstCard()!.id;
    await applyConfigOptimize(msgId, ["loop_control.reserved_context_size"]);
    expect(firstCard()?.configOptimizeProposal?.status).toBe("rolled_back");
  });

  it("撤销 → 调回滚命令,卡片翻 undone", async () => {
    await handleConfigOptimizeProposed(EVT);
    const msgId = firstCard()!.id;
    await applyConfigOptimize(msgId, ["loop_control.reserved_context_size"]);
    await undoConfigOptimize(msgId);
    expect(rollbackMock).toHaveBeenCalledWith("p_ab12cd34", "abc123");
    expect(firstCard()?.configOptimizeProposal?.status).toBe("undone");
  });

  it("「已了解」→ 卡片翻 dismissed(纯展示,不写盘;不是 expired)", async () => {
    await handleConfigOptimizeProposed(EVT);
    const msgId = firstCard()!.id;
    dismissConfigOptimize(msgId);
    expect(firstCard()?.configOptimizeProposal?.status).toBe("dismissed");
    expect(grantMock).not.toHaveBeenCalled();
  });

  it("确认事件(Phase 2)→ 卡片翻已生效", async () => {
    await handleConfigOptimizeProposed(EVT);
    const msgId = firstCard()!.id;
    await applyConfigOptimize(msgId, ["loop_control.reserved_context_size"]);
    await handleConfigOptimizeConfirmed({
      proposal_id: "p_ab12cd34",
      dimensions: ["thinking"],
    });
    expect(firstCard()?.configOptimizeProposal?.confirmed).toBe(true);
    expect(firstCard()?.configOptimizeProposal?.confirmedDimensions).toEqual([
      "thinking",
    ]);
  });

  it("确认事件在页面重载后仍能翻卡片(按 proposal_id 扫 store,不靠内存 map)", async () => {
    await handleConfigOptimizeProposed(EVT);
    const msgId = firstCard()!.id;
    await applyConfigOptimize(msgId, ["loop_control.reserved_context_size"]);
    // 模拟重载:内存 map 清空,持久化的消息还在。
    __resetConfigOptimizeForTests();
    await handleConfigOptimizeConfirmed({
      proposal_id: "p_ab12cd34",
      dimensions: ["thinking"],
    });
    expect(firstCard()?.configOptimizeProposal?.confirmed).toBe(true);
  });
});

// ─── 2026-10-22 双入口路由:设置页 inline / 聊天消息流 ───

const fireHostTurnGuardedMock = vi.hoisted(() => vi.fn());

vi.mock("../hostTurn", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../hostTurn")>();
  return { ...orig, fireHostTurnGuarded: fireHostTurnGuardedMock };
});

import {
  analyzeAgentConfig,
  INLINE_RUN_TTL_MS,
  noteInlineOptimizeTurnFinished,
  noteInlineOptimizeTurnAborted,
} from "../configOptimize";
import { setTurnContext } from "../llmEventListener";
import {
  noteInlineOptimizeTurnStart,
  noteInlineTurnActivity,
} from "../llmEventListener";
import { toastErrorMock } from "../../test/setup";
import { toast } from "../toast";

describe("configOptimize 双入口路由(2026-10-22)", () => {
  // info 档 toast 无 side-channel(见 setup.ts:只有 error / warning 有),
  // 用 spy 打桩断言(同 agentActivation.test.ts / hostTurn.test.ts 先例)。
  let toastInfoSpy: ReturnType<typeof vi.spyOn>;

  beforeEach(() => {
    __resetConfigOptimizeForTests();
    useStore.setState({
      messages: [],
      currentConversationId: "conv-1",
      configOptimizeInline: {},
    });
    fireHostTurnGuardedMock.mockReset().mockResolvedValue("started");
    toastErrorMock.mockClear();
    // spy 打在共享对象上,跨用例累积 —— 每个用例从零开始计数。
    toastInfoSpy = vi.spyOn(toast, "info");
    toastInfoSpy.mockClear();
  });

  it("设置页入口:回合带 inlineOptimizeAgent;started → analyzing 相位", async () => {
    const outcome = await analyzeAgentConfig("kimi-code", "settings");
    expect(outcome).toBe("started");
    expect(fireHostTurnGuardedMock).toHaveBeenCalledWith(
      expect.objectContaining({ inlineOptimizeAgent: "kimi-code", mustReply: true }),
      expect.objectContaining({ cooldownKey: "config-optimize:kimi-code" }),
    );
    expect(useStore.getState().configOptimizeInline["kimi-code"]?.phase).toBe(
      "analyzing",
    );
  });

  it("设置页入口的提案 → origin=settings + hiddenInChat,不上 Chat 屏;相位清除", async () => {
    await analyzeAgentConfig("kimi-code", "settings");
    await handleConfigOptimizeProposed(EVT);
    const card = firstCard();
    expect(card?.configOptimizeProposal?.origin).toBe("settings");
    expect(card?.hiddenInChat).toBe(true);
    expectPhaseCleared("kimi-code");
  });

  it("聊天入口的提案(未登记 inline)→ 照旧进消息流,无 origin / hiddenInChat", async () => {
    await handleConfigOptimizeProposed(EVT);
    const card = firstCard();
    expect(card?.configOptimizeProposal?.origin).toBeUndefined();
    expect(card?.hiddenInChat).toBeUndefined();
  });

  it("回合被闸挡(cooldown)→ 不留 analyzing 相位,后续聊天提案不误路由", async () => {
    fireHostTurnGuardedMock.mockResolvedValue("cooldown");
    const outcome = await analyzeAgentConfig("kimi-code", "settings");
    expect(outcome).toBe("cooldown");
    expectPhaseCleared("kimi-code");
    // 待路由标记已消费:此后聊天入口的提案不进设置页。
    await handleConfigOptimizeProposed(EVT);
    expect(firstCard()?.configOptimizeProposal?.origin).toBeUndefined();
    expect(firstCard()?.hiddenInChat).toBeUndefined();
  });

  it("chat_finished 无提案 → analyzing 推进到 no_suggestions;错误收尾 → failed", async () => {
    await analyzeAgentConfig("kimi-code", "settings");
    noteInlineOptimizeTurnFinished("kimi-code", false);
    expect(useStore.getState().configOptimizeInline["kimi-code"]?.phase).toBe(
      "no_suggestions",
    );
    await analyzeAgentConfig("claude-code", "settings");
    noteInlineOptimizeTurnFinished("claude-code", true);
    expect(useStore.getState().configOptimizeInline["claude-code"]?.phase).toBe(
      "failed",
    );
  });

  it("提案已到达的回合,chat_finished 钩子是 no-op(不覆盖已清除的相位)", async () => {
    await analyzeAgentConfig("kimi-code", "settings");
    await handleConfigOptimizeProposed(EVT);
    noteInlineOptimizeTurnFinished("kimi-code", false);
    expectPhaseCleared("kimi-code");
  });

  // ─── 2026-10-22 review F2:中止路径(⏹ / 新会话)必须通知状态机 ───
  it("回合被中止 → 相位清回初始态(按钮恢复可点),待路由标记被消费", async () => {
    await analyzeAgentConfig("kimi-code", "settings");
    expect(useStore.getState().configOptimizeInline["kimi-code"]?.phase).toBe(
      "analyzing",
    );
    noteInlineOptimizeTurnAborted("kimi-code");
    // 相位清空 = 设置页按钮恢复可点、「分析中」提示消失。
    expectPhaseCleared("kimi-code");
    // 待路由标记已消费:此后**聊天入口**的提案照旧进 Chat 消息流
    // (此前被误判成 inline → 建议卡在 Chat 面板彻底不显示)。
    await handleConfigOptimizeProposed(EVT);
    expect(firstCard()?.configOptimizeProposal?.origin).toBeUndefined();
    expect(firstCard()?.hiddenInChat).toBeUndefined();
  });

  it("回合在相位写入前被中止 → analyzeAgentConfig 也不留 analyzing 相位", async () => {
    // 模拟竞态:回合刚起就被 ⏹(中止通知先到,相位还没写进 store)。
    fireHostTurnGuardedMock.mockImplementation(async () => {
      noteInlineOptimizeTurnAborted("kimi-code");
      return "started";
    });
    await analyzeAgentConfig("kimi-code", "settings");
    expectPhaseCleared("kimi-code");
  });

  it.each([false, true])("回合在启动返回前结束(failed=%s)也落终态", async (failed) => {
    fireHostTurnGuardedMock.mockImplementation(async () => {
      noteInlineOptimizeTurnFinished("kimi-code", failed);
      return "started";
    });
    await analyzeAgentConfig("kimi-code", "settings");
    expect(useStore.getState().configOptimizeInline["kimi-code"]?.phase).toBe(
      failed ? "failed" : "no_suggestions",
    );
  });

  it("提案在启动返回前到达,不重新挂起 analyzing", async () => {
    fireHostTurnGuardedMock.mockImplementation(async () => {
      await handleConfigOptimizeProposed(EVT);
      return "started";
    });
    await analyzeAgentConfig("kimi-code", "settings");
    expect(firstCard()?.configOptimizeProposal?.origin).toBe("settings");
    expectPhaseCleared("kimi-code");
  });

  // ─── 2026-10-22 review F3:启动失败零反馈 ───
  it("启动失败(outcome=failed)→ 有可见反馈 + 相位落到 failed(可重试)", async () => {
    fireHostTurnGuardedMock.mockResolvedValue("failed");
    const outcome = await analyzeAgentConfig("kimi-code", "settings");
    expect(outcome).toBe("failed");
    // 可见反馈(此前这一档没有分支 → 设置页毫无反应,用户以为按钮坏了)。
    expect(toastErrorMock).toHaveBeenCalled();
    expect(useStore.getState().configOptimizeInline["kimi-code"]?.phase).toBe(
      "failed",
    );
    // 待路由标记同样被消费:后续聊天入口的提案不被误路由。
    await handleConfigOptimizeProposed(EVT);
    expect(firstCard()?.configOptimizeProposal?.origin).toBeUndefined();
  });

  // ─── 2026-10-22 review S2-5:busy 零反馈 ───
  // busy 有两条来源:① LLM 正在流式(对话进行中);② runAgent 侧的 busy
  // (IM 渠道在途回合:Rust 注册点让位 / 预检 llm_conv_busy)。②此前
  // **全程无任何提示** —— 用户点「优化配置」→ 什么都没发生(按钮恢复
  // 原状、无 toast、无相位),与本函数自己写的注释「闸门挡下的每种结果
  // 都要有反馈」直接矛盾。
  it("回合被 busy 挡下 → 有可见反馈(此前零反馈)", async () => {
    fireHostTurnGuardedMock.mockResolvedValue("busy");
    const outcome = await analyzeAgentConfig("kimi-code", "settings");
    expect(outcome).toBe("busy");
    expect(toastInfoSpy).toHaveBeenCalled();
    expect(vi.mocked(toast.info).mock.calls[0][0]).toContain("回合在途");
    // 回合压根没发出去 → 不留 analyzing 相位(按钮不该卡住)。
    expectPhaseCleared("kimi-code");
  });

  it("busy 反馈不与 hostTurn 的 busy 闸双弹(闸交给本函数统一给)", async () => {
    fireHostTurnGuardedMock.mockResolvedValue("busy");
    await analyzeAgentConfig("kimi-code", "settings");
    // fireHostTurnGuarded 的 busyPolicy 必须是 "drop" —— 它自己弹过一次
    // 的话,这里再弹就是双弹(用户看到两条同样的提示)。
    expect(fireHostTurnGuardedMock).toHaveBeenCalledWith(
      expect.anything(),
      expect.objectContaining({ busyPolicy: "drop" }),
    );
    expect(toastInfoSpy).toHaveBeenCalledTimes(1);
  });

  // ─── 2026-10-22 review F4-2:异常路径的标记泄漏 ───
  // fireHostTurnGuarded / runAgent **抛异常**(而不是返回 outcome)时,
  // 待路由标记此前没人清 → 之后**聊天入口**对同一 agent 产出的提案被
  // 判成 inline(打 origin="settings" + hiddenInChat)→ 建议卡在 Chat
  // 面板彻底不显示,只出现在设置页。
  it("fireHostTurnGuarded 抛异常 → 待路由标记被清理,之后聊天入口的提案正常进 Chat 流", async () => {
    fireHostTurnGuardedMock.mockRejectedValue(new Error("boom"));
    await expect(analyzeAgentConfig("kimi-code", "settings")).rejects.toThrow(
      "boom",
    );
    await handleConfigOptimizeProposed(EVT);
    expect(firstCard()?.configOptimizeProposal?.origin).toBeUndefined();
    expect(firstCard()?.hiddenInChat).toBeUndefined();
  });

  // ─── 2026-10-22 review F4-3:用户主动取消 ≠ 启动失败 ───
  // 用户按 ⏹ 时,回合被代际闸废弃 → outcome 也是 "failed"。此前这一档
  // 统一弹「分析未能启动(登录态失效或端点不可用)」,把用户自己的取消
  // 说成故障。
  it("回合被用户中止(outcome=failed)→ 弹「已取消」而非「端点不可用」,相位不落 failed", async () => {
    // 模拟 stopAgent 的中止通知先到(回合被代际闸废弃)。
    fireHostTurnGuardedMock.mockImplementation(async () => {
      noteInlineOptimizeTurnAborted("kimi-code");
      return "failed";
    });
    const outcome = await analyzeAgentConfig("kimi-code", "settings");
    expect(outcome).toBe("failed");
    // 可见反馈是「已取消」(info),不是「端点不可用」(error)。
    expect(toastInfoSpy).toHaveBeenCalled();
    expect(vi.mocked(toast.info).mock.calls[0][0]).toContain("分析已取消");
    expect(toastErrorMock).not.toHaveBeenCalled();
    // 相位不落 failed(用户明明是自己取消的)—— 按钮恢复可点。
    expectPhaseCleared("kimi-code");
  });

  // ─── 2026-10-22 review F4-4:回合级路由标记 ───
  // 同一 inline 回合里模型可能调两次 propose(schema 允许)—— 第二张卡
  // 也必须带 origin,否则同一条流程被劈到 Chat 与设置页两个界面。
  it("同一回合的第二次提案也带 origin=settings + hiddenInChat", async () => {
    await analyzeAgentConfig("kimi-code", "settings");
    await handleConfigOptimizeProposed(EVT);
    await handleConfigOptimizeProposed({
      ...EVT,
      proposal_id: "p_second_card",
    });
    const cards = useStore
      .getState()
      .messages.filter((m) => m.configOptimizeProposal);
    expect(cards).toHaveLength(2);
    expect(
      cards.every((m) => m.configOptimizeProposal?.origin === "settings"),
    ).toBe(true);
    expect(cards.every((m) => m.hiddenInChat === true)).toBe(true);
  });

  it("回合结束(chat_finished)后清路由标记 → 之后的聊天入口提案照旧进 Chat 流", async () => {
    await analyzeAgentConfig("kimi-code", "settings");
    await handleConfigOptimizeProposed(EVT);
    // 回合收尾:相位已被提案清掉,钩子对相位是 no-op —— 但路由标记必须
    // 一并清掉(否则标记留到下一次尝试,聊天入口的提案被误判成 inline)。
    noteInlineOptimizeTurnFinished("kimi-code", false);
    await handleConfigOptimizeProposed({
      ...EVT,
      proposal_id: "p_after_turn",
    });
    const last = useStore
      .getState()
      .messages.filter((m) => m.configOptimizeProposal)
      .at(-1);
    expect(last?.configOptimizeProposal?.origin).toBeUndefined();
    expect(last?.hiddenInChat).toBeUndefined();
  });

  it("旧会话迟到的提案不得终结新会话的 inline 分析", async () => {
    await analyzeAgentConfig("kimi-code", "settings");
    noteInlineOptimizeTurnFinished("kimi-code", false);
    useStore.getState().setCurrentConversationId("conv-2");
    await analyzeAgentConfig("kimi-code", "settings");

    await handleConfigOptimizeProposed({
      ...EVT,
      conversation_id: "conv-1",
      proposal_id: "p_stale_old_conversation",
    });

    expect(firstCard()?.configOptimizeProposal?.origin).toBeUndefined();
    expect(useStore.getState().configOptimizeInline["kimi-code"]?.phase).toBe(
      "analyzing",
    );
  });

  it("旧尝试的 failed 返回不得清掉新尝试的路由与相位", async () => {
    let finishFirst!: (outcome: string) => void;
    fireHostTurnGuardedMock.mockImplementationOnce(
      () => new Promise<string>((resolve) => { finishFirst = resolve; }),
    );
    const first = analyzeAgentConfig("kimi-code", "settings");
    await vi.waitFor(() => expect(fireHostTurnGuardedMock).toHaveBeenCalledTimes(1));
    noteInlineOptimizeTurnAborted("kimi-code");

    fireHostTurnGuardedMock.mockResolvedValueOnce("started");
    expect(await analyzeAgentConfig("kimi-code", "settings")).toBe("started");
    finishFirst("failed");
    expect(await first).toBe("failed");

    await handleConfigOptimizeProposed(EVT);
    expect(firstCard()?.configOptimizeProposal?.origin).toBe("settings");
    expectPhaseCleared("kimi-code");
  });

  it("旧尝试的 chat_finished / 中止按 attemptId 丢弃,不影响新尝试", async () => {
    const attemptIds = ["attempt-a", "attempt-b"];
    let idIndex = 0;
    vi.spyOn(crypto, "randomUUID").mockImplementation(() => {
      const id = attemptIds[idIndex++] ?? `attempt-fallback-${idIndex}`;
      return id as ReturnType<typeof crypto.randomUUID>;
    });
    fireHostTurnGuardedMock.mockImplementationOnce(async () => {
      noteInlineOptimizeTurnAborted("kimi-code", {
        attemptId: "attempt-a",
        conversationId: "conv-1",
      });
      return "failed";
    });
    await analyzeAgentConfig("kimi-code", "settings");

    fireHostTurnGuardedMock.mockResolvedValueOnce("started");
    expect(await analyzeAgentConfig("kimi-code", "settings")).toBe("started");
    expect(useStore.getState().configOptimizeInline["kimi-code"]?.phase).toBe(
      "analyzing",
    );

    noteInlineOptimizeTurnFinished("kimi-code", true, {
      attemptId: "attempt-a",
      conversationId: "conv-1",
    });
    noteInlineOptimizeTurnAborted("kimi-code", {
      attemptId: "attempt-a",
      conversationId: "conv-1",
    });
    expect(useStore.getState().configOptimizeInline["kimi-code"]?.phase).toBe(
      "analyzing",
    );
  });
});

// ─── 2026-10-24 复审 R1~R6 ───

describe("configOptimize — 2026-10-24 复审(R1~R6)", () => {
  let toastInfoSpy: ReturnType<typeof vi.spyOn>;

  beforeEach(() => {
    __resetConfigOptimizeForTests();
    useStore.setState({
      messages: [],
      currentConversationId: "conv-1",
      configOptimizeInline: {},
    });
    fireHostTurnGuardedMock.mockReset().mockResolvedValue("started");
    toastErrorMock.mockClear();
    toastInfoSpy = vi.spyOn(toast, "info");
    toastInfoSpy.mockClear();
  });
  afterEach(() => {
    vi.restoreAllMocks();
  });

  // ─── R1:inline 回合的产物任何时候都不进 Chat 可见流 ───
  it("R1:chat_finished 先于提案到达(迟到分发)→ 提案仍归位设置页,不上 Chat 屏", async () => {
    const ids: string[] = [];
    vi.spyOn(crypto, "randomUUID").mockImplementation(() => {
      const id = `attempt-${ids.length}`;
      ids.push(id);
      return id as ReturnType<typeof crypto.randomUUID>;
    });
    await analyzeAgentConfig("kimi-code", "settings");
    const attemptId = ids[0];
    // 回合建会话(listener 登记回合窗口 —— 归属判据的底座)。
    setTurnContext("cs_inline", "conv-1", Date.now(), "kimi-code", attemptId);
    // 回合先收尾,提案事件后到 —— listener 此刻已无在途回合可凭。
    noteInlineOptimizeTurnFinished("kimi-code", false, {
      attemptId,
      conversationId: "conv-1",
    });
    await handleConfigOptimizeProposed(EVT);

    const card = firstCard();
    expect(card?.configOptimizeProposal?.origin).toBe("settings");
    expect(card?.hiddenInChat).toBe(true);
    // Chat 可见流里没有这条提案(核心不变量)。
    expect(
      useStore
        .getState()
        .messages.filter((m) => m.configOptimizeProposal && !m.hiddenInChat),
    ).toHaveLength(0);
    // 迟到提案同样把相位清掉(不留在 no_suggestions 上)。
    expectPhaseCleared("kimi-code");
  });

  it("R1:inline 路由的 attemptId 册内没有 → 卡片仍归位设置页(不丢结果),相位不动", async () => {
    await analyzeAgentConfig("kimi-code", "settings");
    await handleConfigOptimizeProposed(EVT, {
      kind: "inline",
      attemptId: "attempt-不是这次",
      conversationId: "conv-1",
    });
    // 路由是**权威**的(归属判据已判定「这是 inline 回合的产物」)——
    // 册内没有那次尝试只影响相位 bookkeeping,不该把用户的分析结果丢掉。
    const card = firstCard();
    expect(card?.configOptimizeProposal?.origin).toBe("settings");
    expect(card?.hiddenInChat).toBe(true);
    // 当前尝试的相位不被这条(别的尝试的)提案推进。
    expect(useStore.getState().configOptimizeInline["kimi-code"]?.phase).toBe(
      "analyzing",
    );
  });

  it("R1:聊天回合的提案(route.kind=chat)→ 照旧进 Chat 消息流,不被册内 inline 尝试吞掉", async () => {
    await analyzeAgentConfig("kimi-code", "settings");
    await handleConfigOptimizeProposed(EVT, {
      kind: "chat",
      conversationId: "conv-1",
    });
    const card = firstCard();
    expect(card?.configOptimizeProposal?.origin).toBeUndefined();
    expect(card?.hiddenInChat).toBeUndefined();
  });

  // ─── R2:终态匹配只按 attemptId(会话不一致不再整条丢弃) ───
  it("R2:终态通知的会话与发起快照不一致(分析途中切了会话)→ 相位仍推进,busy 闸不死锁", async () => {
    const ids: string[] = [];
    vi.spyOn(crypto, "randomUUID").mockImplementation(() => {
      const id = `attempt-${ids.length}`;
      ids.push(id);
      return id as ReturnType<typeof crypto.randomUUID>;
    });
    await analyzeAgentConfig("kimi-code", "settings");
    expect(useStore.getState().configOptimizeInline["kimi-code"]?.phase).toBe(
      "analyzing",
    );
    // 回合实际会话 = conv-2,发起快照 = conv-1 —— 此前 conversationId
    // 参与匹配 → 整条通知被丢 → 相位永远 analyzing + busy 闸死锁。
    noteInlineOptimizeTurnFinished("kimi-code", false, {
      attemptId: ids[0],
      conversationId: "conv-2",
    });
    expect(useStore.getState().configOptimizeInline["kimi-code"]?.phase).toBe(
      "no_suggestions",
    );
    // busy 闸已解除:再发起一次不再被 busy 挡。
    expect(await analyzeAgentConfig("kimi-code", "settings")).toBe("started");
  });

  it("R2:中止通知的会话与发起快照不一致 → 同样解锁(相位清掉、busy 解除)", async () => {
    const ids: string[] = [];
    vi.spyOn(crypto, "randomUUID").mockImplementation(() => {
      const id = `attempt-${ids.length}`;
      ids.push(id);
      return id as ReturnType<typeof crypto.randomUUID>;
    });
    await analyzeAgentConfig("kimi-code", "settings");
    noteInlineOptimizeTurnAborted("kimi-code", {
      attemptId: ids[0],
      conversationId: "conv-2",
    });
    expectPhaseCleared("kimi-code");
    expect(await analyzeAgentConfig("kimi-code", "settings")).toBe("started");
  });

  // ─── R3:apply 失败必须落到提案消息上 ───
  it("R3:apply 命令失败 → 失败状态写回提案消息(旧提案也看得见),且撤销置灰", async () => {
    await handleConfigOptimizeProposed(EVT);
    const msgId = firstCard()!.id;
    grantMock.mockRejectedValueOnce(new Error("config_optimize_not_authorized"));
    await expect(
      applyConfigOptimize(msgId, ["loop_control.reserved_context_size"]),
    ).rejects.toThrow("config_optimize_not_authorized");
    const card = firstCard();
    // 失败状态落在**提案消息**上(不依赖面板的局部态 —— 面板的失败痕迹
    // 会被「换提案 / 换 agent」的视图闸挡掉)。
    expect(card?.configOptimizeProposal?.status).toBe("apply_error");
    // 命令抛错 = 没写进磁盘 → 撤销不可用。
    expect(card?.configOptimizeProposal?.undoAvailable).toBe(false);
  });

  // ─── R4:无册内尝试的中止通知不得污染中止计数 ───
  it("R4:册内没有 inline 尝试时的中止通知 → 不计入中止计数(真实启动失败不被说成「已取消」)", async () => {
    // 聊天入口的分析回合(册内**没有** inline 尝试)期间收到一条中止
    // 通知(例如普通对话回合被 ⏹)。它与本次尝试无关,不得进中止计数 ——
    // 计数一变,本次的 outcome="failed" 就被说成「用户取消」。
    fireHostTurnGuardedMock.mockImplementation(async () => {
      noteInlineOptimizeTurnAborted("kimi-code");
      return "failed";
    });
    const outcome = await analyzeAgentConfig("kimi-code", "chat");
    expect(outcome).toBe("failed");
    // 反馈是「启动失败」(error),不是「已取消」(info)。
    expect(toastErrorMock).toHaveBeenCalled();
    expect(toastInfoSpy).not.toHaveBeenCalled();
  });

  // ─── R5:run 长期停在 active → TTL 兜底 ───
  it("R5:回合终态通知一直没来 → TTL 到期后相位清掉、busy 闸解除", async () => {
    vi.useFakeTimers();
    try {
      await analyzeAgentConfig("kimi-code", "settings");
      expect(useStore.getState().configOptimizeInline["kimi-code"]?.phase).toBe(
        "analyzing",
      );
      await vi.advanceTimersByTimeAsync(INLINE_RUN_TTL_MS + 1);
      // 相位清掉(设置页按钮恢复可点)。
      expectPhaseCleared("kimi-code");
      // 可见反馈(不能静默地把用户的分析丢掉)。
      expect(toastInfoSpy).toHaveBeenCalled();
      // busy 闸解除:再发起一次不再被 busy 挡。
      expect(await analyzeAgentConfig("kimi-code", "settings")).toBe("started");
    } finally {
      vi.useRealTimers();
    }
  });

  // ─── R6:相位条目保留(会话过滤在提案到达后仍生效) ───
  it("R6:提案到达 → 相位条目保留(会话过滤仍按 conversationId 生效)", async () => {
    await analyzeAgentConfig("kimi-code", "settings");
    await handleConfigOptimizeProposed(EVT);
    const entry = useStore.getState().configOptimizeInline["kimi-code"];
    // 相位清了,条目保留 —— 条目里的会话 id 是设置页过滤的依据。
    expect(entry?.phase ?? null).toBeNull();
    expect(entry?.conversationId).toBe("conv-1");
  });
});

// ─── 2026-10-24 缺陷 3(TTL 纯墙钟误杀「仍在跑但偏慢」的分析)────────

describe("configOptimize — inline 尝试的 TTL 兜底(2026-10-24 缺陷 3)", () => {
  let toastInfoSpy: ReturnType<typeof vi.spyOn>;
  let attemptIds: string[] = [];

  beforeEach(() => {
    __resetConfigOptimizeForTests();
    useStore.setState({
      messages: [],
      currentConversationId: "conv-1",
      configOptimizeInline: {},
    });
    fireHostTurnGuardedMock.mockReset().mockResolvedValue("started");
    toastErrorMock.mockClear();
    attemptIds = [];
    vi.spyOn(crypto, "randomUUID").mockImplementation(() => {
      const id = `attempt-${attemptIds.length}`;
      attemptIds.push(id);
      return id as ReturnType<typeof crypto.randomUUID>;
    });
    toastInfoSpy = vi.spyOn(toast, "info");
    toastInfoSpy.mockClear();
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.useRealTimers();
  });

  it("正常分析跨过 5 分钟不被回收(墙钟上限 15 分钟)", async () => {
    vi.useFakeTimers();
    await analyzeAgentConfig("kimi-code", "settings");
    expect(useStore.getState().configOptimizeInline["kimi-code"]?.phase).toBe(
      "analyzing",
    );
    // 跨过 5 分钟:分析仍在跑,不得被回收(此前纯墙钟 5 分钟会在这里
    // 把相位清掉、busy 闸解除,随后到达的提案被整条丢弃)。
    await vi.advanceTimersByTimeAsync(5 * 60 * 1000);
    expect(useStore.getState().configOptimizeInline["kimi-code"]?.phase).toBe(
      "analyzing",
    );
    expect(toastInfoSpy).not.toHaveBeenCalled();
    // busy 闸仍在:同 agent 不能再起第二个 inline 回合。
    expect(await analyzeAgentConfig("kimi-code", "settings")).toBe("busy");
  });

  it("回合仍在吐事件(活性)→ 续期,不回收", async () => {
    vi.useFakeTimers();
    await analyzeAgentConfig("kimi-code", "settings");
    const attemptId = attemptIds[0];
    // 跨过整个 TTL,但回合期间一直在吐事件 → 续期。
    for (let i = 0; i < 3; i++) {
      await vi.advanceTimersByTimeAsync(INLINE_RUN_TTL_MS - 1000);
      noteInlineTurnActivity(attemptId);
    }
    await vi.advanceTimersByTimeAsync(2000);
    // 仍在 analyzing,没被回收。
    expect(useStore.getState().configOptimizeInline["kimi-code"]?.phase).toBe(
      "analyzing",
    );
    expect(toastInfoSpy).not.toHaveBeenCalled();
  });

  it("超时回收用**独立文案**(不是「分析已取消」—— 用户没取消)", async () => {
    vi.useFakeTimers();
    await analyzeAgentConfig("kimi-code", "settings");
    await vi.advanceTimersByTimeAsync(INLINE_RUN_TTL_MS + 1);
    expectPhaseCleared("kimi-code");
    expect(toastInfoSpy).toHaveBeenCalledTimes(1);
    const text = String(vi.mocked(toast.info).mock.calls[0][0]);
    expect(text).toContain("没有进展");
    expect(text).not.toContain("已取消");
  });

  it("TTL 定时器在回合终态后被清理(不误回收、不泄漏)", async () => {
    vi.useFakeTimers();
    await analyzeAgentConfig("kimi-code", "settings");
    const attemptId = attemptIds[0];
    // 回合正常收尾 → 定时器清掉。
    noteInlineOptimizeTurnFinished("kimi-code", false, {
      attemptId,
      conversationId: "conv-1",
    });
    await vi.advanceTimersByTimeAsync(INLINE_RUN_TTL_MS + 1);
    // 终态之后不该再有 TTL 回收反馈。
    expect(toastInfoSpy).not.toHaveBeenCalled();
  });

  it("新尝试取代旧尝试 → 旧定时器不误回收新尝试", async () => {
    vi.useFakeTimers();
    await analyzeAgentConfig("kimi-code", "settings");
    const attemptIdA = attemptIds[0];
    noteInlineOptimizeTurnFinished("kimi-code", false, {
      attemptId: attemptIdA,
      conversationId: "conv-1",
    });
    // 新尝试(B):A 的定时器已被清,只有 B 有定时器。
    await analyzeAgentConfig("kimi-code", "settings");
    await vi.advanceTimersByTimeAsync(INLINE_RUN_TTL_MS + 1);
    // 只回收一次(B),A 不会再来一次。
    expect(toastInfoSpy).toHaveBeenCalledTimes(1);
    expectPhaseCleared("kimi-code");
  });

  it("测试重置把 TTL 定时器一并清掉(无泄漏)", async () => {
    vi.useFakeTimers();
    await analyzeAgentConfig("kimi-code", "settings");
    __resetConfigOptimizeForTests();
    await vi.advanceTimersByTimeAsync(INLINE_RUN_TTL_MS + 1);
    expect(toastInfoSpy).not.toHaveBeenCalled();
  });
});

// ─── 2026-10-24 缺陷 4(attemptId 两处兜底铸出不同 id)──────────────

describe("configOptimize — attemptId 的单一来源(2026-10-24 缺陷 4)", () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("调用方给的 id 原样透传;缺省时由唯一工厂生成(两次不同)", () => {
    // 显式 id → 原样透传(册内登记的 id 与 listener 携带的 id 同一个)。
    expect(noteInlineOptimizeTurnStart("kimi-code", "fixed-id")).toBe(
      "fixed-id",
    );
    // 缺省 → 唯一工厂生成(每次不同,不会与别处撞号)。
    const a = noteInlineOptimizeTurnStart("kimi-code");
    const b = noteInlineOptimizeTurnStart("kimi-code");
    expect(a).toBeTruthy();
    expect(b).toBeTruthy();
    expect(a).not.toBe(b);
    // 非 inline 回合 → 无 id。
    expect(noteInlineOptimizeTurnStart(null)).toBeUndefined();
  });

  it("同一次尝试:册内登记的 id 与 listener 回合携带的 id 一致", async () => {
    __resetConfigOptimizeForTests();
    useStore.setState({
      messages: [],
      currentConversationId: "conv-1",
      configOptimizeInline: {},
    });
    fireHostTurnGuardedMock.mockReset().mockResolvedValue("started");
    const ids: string[] = [];
    vi.spyOn(crypto, "randomUUID").mockImplementation(() => {
      const id = `attempt-${ids.length}`;
      ids.push(id);
      return id as ReturnType<typeof crypto.randomUUID>;
    });
    await analyzeAgentConfig("kimi-code", "settings");
    const attemptId = ids[0];
    // listener 侧用**同一个** id 建会话(生产路径:llm.ts 把
    // noteInlineOptimizeTurnStart 返回的 id 一路带到 setTurnContext)。
    setTurnContext("cs_inline", "conv-1", Date.now(), "kimi-code", attemptId);
    // 提案到达 → 归位设置页 + 推进相位(相位被清 = 按 id 找得到册内记录)。
    await handleConfigOptimizeProposed(EVT, {
      kind: "inline",
      attemptId,
      conversationId: "conv-1",
    });
    const card = firstCard();
    expect(card?.configOptimizeProposal?.origin).toBe("settings");
    expectPhaseCleared("kimi-code");
  });
});
