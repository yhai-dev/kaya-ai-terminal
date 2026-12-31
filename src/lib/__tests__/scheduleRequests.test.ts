import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

// mock 方式照 configEditGrants.test.ts:../llm 只在 respond 时动态
// import,用工厂 mock 干净拦截;toast 走 setup.ts 的全局 side-channel
// (toastWarningMock)。

const runAgentMock = vi.hoisted(() => vi.fn());
vi.mock("../llm", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../llm")>();
  return { ...orig, runAgent: runAgentMock };
});

import {
  __resetScheduleRequestsForTests,
  enableResetTarget,
  handleScheduleChangeRequest,
  respondScheduleChange,
  scheduleChangeSummary,
} from "../scheduleRequests";
import { useStore } from "../store";
import { useAuth } from "../auth";
import i18n from "i18next";
import { toastWarningMock, setTestLocale } from "../../test/setup";
import { toast } from "../toast";

// 2026-10-10(Task 5,spec §6):fireHostTurn 收敛 hostTurn 公共原语后新增
// auth 闸 —— 授权落定补回合的用例需要已落定 + 已登录 + 付费快照才放行。
const PAID_SNAPSHOT = {
  user_id: "usr_t", provider: "wechat", plan: "trial", status: "active",
  has_access: true,
  trial_expires_at: new Date(Date.now() + 5 * 86400000).toISOString(),
  subscription_expires_at: null,
} as never;

const ADD_EVT = {
  change_id: "sc_add_1",
  conversation_id: "conv-1",
  action: "add" as const,
  prompt: "汇报终端状态",
  schedule_kind: "interval" as const,
  interval_minutes: 5,
  max_runs: 10,
};

/** 消息流里第一张 scheduleRequest 卡片。 */
function firstCard() {
  return useStore.getState().messages.find((m) => m.scheduleRequest);
}

describe("scheduleRequests", () => {
  beforeEach(() => {
    __resetScheduleRequestsForTests();
    // currentConversationId 设为 conv-1:孤儿对账只给「活着的
    // conversation」补卡(同 configEditGrants.test.ts 的约定)。
    // schedules/llmStreaming 复位,防共享 store 脏态串测试。
    useStore.setState({
      messages: [],
      currentConversationId: "conv-1",
      llmStreaming: false,
      schedules: [],
    });
    useAuth.setState({ settled: true, snapshot: PAID_SNAPSHOT });
    toastWarningMock.mockClear();
    // 授权落定会补 host 回合:全文件拦掉 runAgent,否则任何 allow 用例
    // 都会把真实回合跑起来。
    runAgentMock.mockClear();
    runAgentMock.mockResolvedValue(undefined);
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("appends a pending schedule-change card message (snake_case → camelCase 映射)", async () => {
    await handleScheduleChangeRequest(ADD_EVT);
    const card = firstCard();
    expect(card?.scheduleRequest).toMatchObject({
      changeId: "sc_add_1",
      action: "add",
      status: "pending",
      prompt: "汇报终端状态",
      scheduleKind: "interval",
      intervalMinutes: 5,
      maxRuns: 10,
    });
    expect(useStore.getState().schedules).toEqual([]); // 未批准不落 store
  });

  it("supersedes the previous pending card of the same fingerprint", async () => {
    await handleScheduleChangeRequest(ADD_EVT);
    await handleScheduleChangeRequest({ ...ADD_EVT, change_id: "sc_add_2" });
    const cards = useStore.getState().messages.filter((m) => m.scheduleRequest);
    expect(cards).toHaveLength(2);
    expect(cards[0].scheduleRequest?.status).toBe("superseded");
    expect(cards[1].scheduleRequest?.status).toBe("pending");
  });

  it("不同指纹的 pending 卡片不被 supersede", async () => {
    await handleScheduleChangeRequest(ADD_EVT);
    await handleScheduleChangeRequest({ ...ADD_EVT, interval_minutes: 15 });
    const cards = useStore.getState().messages.filter((m) => m.scheduleRequest);
    expect(cards).toHaveLength(2);
    expect(cards[0].scheduleRequest?.status).toBe("pending");
    expect(cards[1].scheduleRequest?.status).toBe("pending");
  });

  it("respondScheduleChange(add, allow) → addSchedule 落 store + 卡片 granted + 补 host 回合", async () => {
    await handleScheduleChangeRequest(ADD_EVT);
    const card = firstCard()!;
    await respondScheduleChange(card.id, true);
    const s = useStore.getState().schedules;
    expect(s).toHaveLength(1);
    expect(s[0]).toMatchObject({
      prompt: "汇报终端状态",
      kind: "interval",
      intervalMinutes: 5,
      maxRuns: 10,
      enabled: true,
    });
    expect(
      useStore.getState().messages.find((m) => m.id === card.id)?.scheduleRequest?.status,
    ).toBe("granted");
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1), { timeout: 5_000 });
    const arg = runAgentMock.mock.calls[0]![0];
    expect(arg.messageKind).toBe("host");
    expect(arg.userText).toContain("汇报终端状态");
    // 2026-09-07(简单有效):displayText 只含一句事实,不含 LLM 指令
    // (「不要重复调用 schedule_manage」等纪律文案留在 userText 给模型)。
    // 2026-09-07(review round-3 G-3):displayText 不再重复卡片终态行的
    // 变更摘要(紧挨着的 grant-summary 行已展示),只留「继续」语义。
    expect(arg.displayText).toBe("已批准该变更,正在让 AI 继续…");
    expect(arg.displayText).not.toContain("汇报终端状态");
    expect(arg.displayText).not.toContain("schedule_manage");
  });

  it("respondScheduleChange(deny) → 仅翻 denied,不落 store、不补回合", async () => {
    await handleScheduleChangeRequest(ADD_EVT);
    const card = firstCard()!;
    await respondScheduleChange(card.id, false);
    expect(
      useStore.getState().messages.find((m) => m.id === card.id)?.scheduleRequest?.status,
    ).toBe("denied");
    expect(useStore.getState().schedules).toEqual([]);
    await new Promise((r) => setTimeout(r, 0)); // 让动态 import 有机会落地
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  it("respondScheduleChange 对非 pending 卡片 no-op", async () => {
    await handleScheduleChangeRequest(ADD_EVT);
    const card = firstCard()!;
    await respondScheduleChange(card.id, true);
    await respondScheduleChange(card.id, false);
    expect(
      useStore.getState().messages.find((m) => m.id === card.id)?.scheduleRequest?.status,
    ).toBe("granted");
    expect(useStore.getState().schedules).toHaveLength(1);
  });

  it("remove:目标在 → removeSchedule 生效 + granted + 补 host 回合", async () => {
    useStore.getState().addSchedule({
      prompt: "旧任务",
      kind: "interval",
      intervalMinutes: 30,
      enabled: true,
    });
    const target = useStore.getState().schedules[0]!;
    await handleScheduleChangeRequest({
      change_id: "sc_rm_1",
      conversation_id: "conv-1",
      action: "remove",
      schedule_id: target.id,
    });
    const card = firstCard()!;
    await respondScheduleChange(card.id, true);
    expect(useStore.getState().schedules).toEqual([]);
    expect(
      useStore.getState().messages.find((m) => m.id === card.id)?.scheduleRequest?.status,
    ).toBe("granted");
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1), { timeout: 5_000 });
  });

  it("set_enabled:目标在 → setScheduleEnabled 生效", async () => {
    useStore.getState().addSchedule({
      prompt: "旧任务",
      kind: "daily",
      dailyTime: "09:00",
      enabled: true,
    });
    const target = useStore.getState().schedules[0]!;
    await handleScheduleChangeRequest({
      change_id: "sc_se_1",
      conversation_id: "conv-1",
      action: "set_enabled",
      schedule_id: target.id,
      enabled: false,
    });
    const card = firstCard()!;
    await respondScheduleChange(card.id, true);
    expect(useStore.getState().schedules[0]!.enabled).toBe(false);
    expect(
      useStore.getState().messages.find((m) => m.id === card.id)?.scheduleRequest?.status,
    ).toBe("granted");
  });

  it("set_enabled:重新启用跑满任务 → 摘要带重置提示(summaryEnableReset),host 回合文案自动带上(2026-09-03 review)", async () => {
    // 跑满态:maxRuns=2 且 runCount=2(recordScheduleRun 自动停用)。
    // 用户批准「启用」时 setScheduleEnabled 会静默重置 runCount=0
    // (「再来 N 次」)—— 摘要不带重置提示的话用户不知道旧计数被清零。
    useStore.getState().addSchedule({
      prompt: "旧任务",
      kind: "interval",
      intervalMinutes: 30,
      enabled: true,
      maxRuns: 2,
    });
    const target = useStore.getState().schedules[0]!;
    useStore.getState().recordScheduleRun(target.id, 1000);
    useStore.getState().recordScheduleRun(target.id, 2000);
    expect(useStore.getState().schedules[0]!.enabled).toBe(false); // 已跑满
    const tSpy = vi.spyOn(i18n, "t");
    await handleScheduleChangeRequest({
      change_id: "sc_se_reset",
      conversation_id: "conv-1",
      action: "set_enabled",
      schedule_id: target.id,
      enabled: true,
    });
    const card = firstCard()!;
    await respondScheduleChange(card.id, true);
    const s = useStore.getState().schedules[0]!;
    expect(s.enabled).toBe(true);
    expect(s.runCount).toBe(0); // 重置语义不变
    // 摘要走的是带重置提示的新 i18n key({{label}}/{{max}} 插值;
    // label 是裸 prompt 文本,引号在 i18n key 里(zh「」/ en "",
    // 与 summaryAdd 同惯例)—— review round-2 E1)
    expect(tSpy).toHaveBeenCalledWith("chat:scheduleRequest.summaryEnableReset", {
      label: "旧任务",
      max: 2,
    });
    expect(
      useStore.getState().messages.find((m) => m.id === card.id)?.scheduleRequest?.status,
    ).toBe("granted");
    // host 回合文案经 summary 自动带上重置说明 + prompt 标签(不再带裸 id)
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1), { timeout: 5_000 });
    expect(runAgentMock.mock.calls[0]![0].userText).toContain("重置");
    expect(runAgentMock.mock.calls[0]![0].userText).toContain("旧任务");
    expect(runAgentMock.mock.calls[0]![0].userText).not.toContain(target.id);
  });

  it("set_enabled:启用未跑满任务 → 摘要仍是普通 summaryEnable(不带重置提示)", async () => {
    useStore.getState().addSchedule({
      prompt: "旧任务",
      kind: "interval",
      intervalMinutes: 30,
      enabled: false,
      maxRuns: 5,
    });
    const target = useStore.getState().schedules[0]!;
    useStore.getState().recordScheduleRun(target.id, 1000); // runCount=1 < 5
    useStore.getState().setScheduleEnabled(target.id, false);
    const tSpy = vi.spyOn(i18n, "t");
    await handleScheduleChangeRequest({
      change_id: "sc_se_normal",
      conversation_id: "conv-1",
      action: "set_enabled",
      schedule_id: target.id,
      enabled: true,
    });
    const card = firstCard()!;
    await respondScheduleChange(card.id, true);
    expect(tSpy).not.toHaveBeenCalledWith(
      "chat:scheduleRequest.summaryEnableReset",
      expect.anything(),
    );
    expect(useStore.getState().schedules[0]!.runCount).toBe(1); // 未跑满不重置
  });

  it("set_enabled:缺 enabled 字段 → failClosed(toast + expired),不静默 disable、不落 mutation(2026-09-03 review)", async () => {
    // Rust 工具层已拒,理论不可达;但 fail 方向必须是 failClosed
    // (与 add 参数非法同款),而不是按 `card.enabled === true` 静默
    // 当成 disable 生效。
    useStore.getState().addSchedule({
      prompt: "旧任务",
      kind: "interval",
      intervalMinutes: 30,
      enabled: true,
    });
    const target = useStore.getState().schedules[0]!;
    await handleScheduleChangeRequest({
      change_id: "sc_se_missing",
      conversation_id: "conv-1",
      action: "set_enabled",
      schedule_id: target.id,
      // enabled 字段缺失
    });
    const card = firstCard()!;
    await respondScheduleChange(card.id, true);
    expect(toastWarningMock).toHaveBeenCalled();
    expect(
      useStore.getState().messages.find((m) => m.id === card.id)?.scheduleRequest?.status,
    ).toBe("expired");
    expect(useStore.getState().schedules[0]!.enabled).toBe(true); // 未被静默 disable
    await new Promise((r) => setTimeout(r, 0)); // failClosed 不补回合
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  it("summaryEnableReset 的 zh/en 双侧 parity(新 key 两边都加)", () => {
    const zh = i18n.t("chat:scheduleRequest.summaryEnableReset", { label: "s1", max: 3 });
    expect(zh).toContain("s1");
    expect(zh).toContain("3");
    setTestLocale("en");
    const en = i18n.t("chat:scheduleRequest.summaryEnableReset", { label: "s1", max: 3 });
    expect(en).toContain("s1");
    expect(en).toContain("3");
    expect(en).not.toBe("chat:scheduleRequest.summaryEnableReset"); // 未回退成裸 key
  });

  it("remove:目标已被用户手删 → toast + 卡片翻 expired + 补 host 回合告知目标不存在", async () => {
    await handleScheduleChangeRequest({
      change_id: "sc_rm_gone",
      conversation_id: "conv-1",
      action: "remove",
      schedule_id: "sch_gone",
    });
    const card = firstCard()!;
    await respondScheduleChange(card.id, true);
    expect(toastWarningMock).toHaveBeenCalled();
    expect(
      useStore.getState().messages.find((m) => m.id === card.id)?.scheduleRequest?.status,
    ).toBe("expired");
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1), { timeout: 5_000 });
    expect(runAgentMock.mock.calls[0]![0].userText).toContain("已不存在");
  });

  it("add 参数非法(intervalMinutes < 1)fail-closed:toast + expired,不落 store、不补回合", async () => {
    await handleScheduleChangeRequest({ ...ADD_EVT, interval_minutes: 0 });
    const card = firstCard()!;
    await respondScheduleChange(card.id, true);
    expect(toastWarningMock).toHaveBeenCalled();
    expect(
      useStore.getState().messages.find((m) => m.id === card.id)?.scheduleRequest?.status,
    ).toBe("expired");
    expect(useStore.getState().schedules).toEqual([]);
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  it("add 参数非法(daily 时间越界 / prompt 空)fail-closed", async () => {
    await handleScheduleChangeRequest({
      change_id: "sc_bad_d",
      conversation_id: "conv-1",
      action: "add",
      prompt: "日报",
      schedule_kind: "daily",
      daily_time: "25:00",
    });
    const card1 = firstCard()!;
    await respondScheduleChange(card1.id, true);
    expect(toastWarningMock).toHaveBeenCalled();
    expect(useStore.getState().schedules).toEqual([]);

    toastWarningMock.mockClear();
    await handleScheduleChangeRequest({
      change_id: "sc_bad_p",
      conversation_id: "conv-1",
      action: "add",
      prompt: "   ",
      schedule_kind: "interval",
      interval_minutes: 5,
    });
    const cards = useStore.getState().messages.filter((m) => m.scheduleRequest);
    await respondScheduleChange(cards[1]!.id, true);
    expect(toastWarningMock).toHaveBeenCalled();
    expect(useStore.getState().schedules).toEqual([]);
  });

  it("回合在跑时授权落定不补回合(在途回合的 list 自然看到新状态)", async () => {
    useStore.getState().setLLMStreaming(true);
    try {
      await handleScheduleChangeRequest(ADD_EVT);
      const card = firstCard()!;
      await respondScheduleChange(card.id, true);
      await new Promise((r) => setTimeout(r, 0));
      expect(runAgentMock).not.toHaveBeenCalled();
      // 但 store 变更照常生效
      expect(useStore.getState().schedules).toHaveLength(1);
    } finally {
      useStore.getState().setLLMStreaming(false);
    }
  });

  // 孤儿对账(同 configEditGrants):死 conversation 不补卡直接清;
  // 活着的 conversation 卡片被淘汰时自动补一张新 pending 卡。
  it("新会话重置 currentConversationId 后:死 conversation 的孤儿不补卡、条目清除", async () => {
    await handleScheduleChangeRequest(ADD_EVT);
    useStore.getState().startNewChatSession();
    expect(useStore.getState().messages.filter((m) => m.scheduleRequest)).toHaveLength(0);
    // 条目已清:后续 messages 变化也不会再复活这张卡
    useStore.getState().pushMessage({ role: "user", content: "hi" });
    expect(useStore.getState().messages.filter((m) => m.scheduleRequest)).toHaveLength(0);
  });

  it("messages 被清空但 conversation 还活着:pending 卡片自动重发,用户仍可 respond", async () => {
    await handleScheduleChangeRequest(ADD_EVT);
    useStore.setState({ messages: [] }); // conversation 未换,仅消息流清空
    const card = firstCard();
    expect(card?.scheduleRequest).toMatchObject({
      changeId: "sc_add_1",
      action: "add",
      status: "pending",
    });
    await respondScheduleChange(card!.id, true);
    expect(useStore.getState().schedules).toHaveLength(1);
  });

  it("capMessages 淘汰 pending 卡片后自动重发", async () => {
    await handleScheduleChangeRequest(ADD_EVT);
    const st = useStore.getState();
    for (let i = 0; i < 1001; i++) {
      st.pushMessage({ role: "user", content: `m${i}` });
    }
    const cards = useStore.getState().messages.filter((m) => m.scheduleRequest);
    expect(cards).toHaveLength(1);
    expect(cards[0]!.scheduleRequest?.status).toBe("pending");
  });

  it("scheduleChangeSummary:add/remove/set_enabled 各动作生成人类可读摘要", () => {
    expect(
      scheduleChangeSummary({
        changeId: "x",
        action: "add",
        status: "pending",
        prompt: "巡检",
        scheduleKind: "interval",
        intervalMinutes: 5,
        maxRuns: 10,
      }),
    ).toContain("巡检");
    expect(
      scheduleChangeSummary({ changeId: "x", action: "remove", status: "pending", scheduleId: "sch_9" }),
    ).toContain("sch_9");
    expect(
      scheduleChangeSummary({
        changeId: "x",
        action: "set_enabled",
        status: "pending",
        scheduleId: "sch_9",
        enabled: false,
      }),
    ).toContain("sch_9");
  });

  // 2026-09-07(review round-2 E1):remove/enable/disable 摘要此前直接插
  // 裸 UUID(scheduleId)—— Settings → 定时任务列表只显示 prompt,用户
  // 没有任何 id→prompt 对照面,审批破坏性变更(remove/disable)等于盲批。
  // 修:摘要经 live store 解析 id → 「prompt」标签,查不到(陈旧卡片)
  // 才回落原始 id。
  it("scheduleChangeSummary:remove/set_enabled 摘要显示「prompt」标签而非裸 id", () => {
    useStore.getState().addSchedule({
      prompt: "每天早 9 点巡检生产日志",
      kind: "interval",
      intervalMinutes: 30,
      enabled: true,
    });
    const target = useStore.getState().schedules[0]!;
    const reqs = [
      { changeId: "x", action: "remove" as const, status: "pending" as const, scheduleId: target.id },
      { changeId: "x", action: "set_enabled" as const, status: "pending" as const, scheduleId: target.id, enabled: false },
      { changeId: "x", action: "set_enabled" as const, status: "pending" as const, scheduleId: target.id, enabled: true },
    ];
    for (const req of reqs) {
      const s = scheduleChangeSummary(req);
      expect(s).toContain("每天早 9 点巡检生产日志");
      expect(s).not.toContain(target.id);
    }
    // 引号在 i18n key 里(zh「」),不在 label 里 —— en 侧才能用 ASCII
    // 引号渲染(与 summaryAdd 同惯例;E1 初版把「」焊死在 label 上,
    // en 界面出现 CJK 括号)。
    expect(scheduleChangeSummary(reqs[0]!)).toContain("「");
  });

  it("scheduleChangeSummary:label 的 prompt 超 40 code point 截断(与 add 摘要同尺)", () => {
    const long = "检".repeat(50);
    useStore.getState().addSchedule({
      prompt: long,
      kind: "interval",
      intervalMinutes: 30,
      enabled: true,
    });
    const target = useStore.getState().schedules[0]!;
    const s = scheduleChangeSummary({
      changeId: "x",
      action: "remove",
      status: "pending",
      scheduleId: target.id,
    });
    expect(s).toContain(`${"检".repeat(40)}…`);
    expect(s).not.toContain(long);
  });

  it("enableResetTarget 返回 prompt 标签(重置摘要同样不插裸 id)", () => {
    useStore.getState().addSchedule({
      prompt: "跑满任务",
      kind: "interval",
      intervalMinutes: 30,
      enabled: true,
      maxRuns: 1,
    });
    const target = useStore.getState().schedules[0]!;
    useStore.getState().recordScheduleRun(target.id, 1000);
    const reset = enableResetTarget(target.id);
    expect(reset).not.toBeNull();
    expect(reset!.label).toContain("跑满任务");
    expect(reset!.max).toBe(1);
  });

  // 2026-09-07(review round-3 F-1,Agent F render 探针实证):批准 remove
  // 后卡片每次 render 重算 summary,但任务已被 removeSchedule 删掉 ——
  // scheduleLabel live 查找落空回落裸 UUID,用户看着摘要从 prompt 翻成
  // UUID,持久记录(终态行)也只剩 UUID。修:终态行渲染决策时快照。
  it("granted remove 卡:任务已删,summarySnapshot 保住 prompt 标签", async () => {
    useStore.getState().addSchedule({
      prompt: "每天早 9 点巡检生产日志",
      kind: "interval",
      intervalMinutes: 30,
      enabled: true,
    });
    const target = useStore.getState().schedules[0]!;
    await handleScheduleChangeRequest({
      change_id: "sc_rm_snap",
      conversation_id: "conv-1",
      action: "remove",
      schedule_id: target.id,
    });
    const card = firstCard()!;
    await respondScheduleChange(card.id, true);
    const done = useStore.getState().messages.find((m) => m.id === card.id)!;
    expect(done.scheduleRequest?.status).toBe("granted");
    expect(useStore.getState().schedules).toEqual([]); // 任务已删
    expect(done.scheduleRequest?.summarySnapshot).toContain("每天早 9 点巡检生产日志");
    expect(done.scheduleRequest?.summarySnapshot).not.toContain(target.id);
  });

  it("denied 卡同样落快照(终态行可读性由快照承担)", async () => {
    useStore.getState().addSchedule({
      prompt: "巡检",
      kind: "interval",
      intervalMinutes: 30,
      enabled: true,
    });
    const target = useStore.getState().schedules[0]!;
    await handleScheduleChangeRequest({
      change_id: "sc_rm_deny",
      conversation_id: "conv-1",
      action: "remove",
      schedule_id: target.id,
    });
    const card = firstCard()!;
    await respondScheduleChange(card.id, false);
    const done = useStore.getState().messages.find((m) => m.id === card.id)!;
    expect(done.scheduleRequest?.status).toBe("denied");
    expect(done.scheduleRequest?.summarySnapshot).toContain("巡检");
  });

  // review round-4 I-2:stale 分支(目标在卡片挂起期间被用户手删)此前用
  // 决策时 live 重算覆盖 summarySnapshot —— 此时任务已删,live 重算只剩
  // 裸 UUID,把创建时快照(prompt 标签)冲掉。修:stale 分支优先保留
  // 创建时快照。
  it("stale expired 卡保留创建时快照(目标挂起期间被手删,不回退裸 UUID)", async () => {
    useStore.getState().addSchedule({
      prompt: "每小时同步 staging 配置",
      kind: "interval",
      intervalMinutes: 60,
      enabled: true,
    });
    const target = useStore.getState().schedules[0]!;
    await handleScheduleChangeRequest({
      change_id: "sc_rm_stale",
      conversation_id: "conv-1",
      action: "remove",
      schedule_id: target.id,
    });
    const card = firstCard()!;
    // 卡片挂起期间用户手动删掉了目标任务。
    useStore.getState().removeSchedule(target.id);
    await respondScheduleChange(card.id, true);
    const done = useStore.getState().messages.find((m) => m.id === card.id)!;
    expect(done.scheduleRequest?.status).toBe("expired");
    expect(done.scheduleRequest?.summarySnapshot).toContain("每小时同步 staging 配置");
    expect(done.scheduleRequest?.summarySnapshot).not.toContain(target.id);
  });

  // review round-5 M-1:deny 分支是同一缺陷的兄弟 —— 目标在挂起期间
  // 被手删后点「拒绝」,决策时 live 重算的 scheduleLabel 同样回落裸
  // UUID(deny 不补 host 回合,纯终态行显示,但终端行裸 UUID 正是
  // round-4 I-2 修掉的缺陷类)。failClosed 分支不可达此退化(目标
  // 存在性检查在 failClosed 之前),但与 deny/stale 共用同一把尺
  // (decisionSnapshot)单点化。
  it("deny 终态卡保留创建时快照(目标挂起期间被手删,不回退裸 UUID)", async () => {
    useStore.getState().addSchedule({
      prompt: "每两小时巡检代理健康",
      kind: "interval",
      intervalMinutes: 120,
      enabled: true,
    });
    const target = useStore.getState().schedules[0]!;
    await handleScheduleChangeRequest({
      change_id: "sc_rm_deny_stale",
      conversation_id: "conv-1",
      action: "remove",
      schedule_id: target.id,
    });
    const card = firstCard()!;
    // 卡片挂起期间用户手动删掉了目标任务,然后点了「拒绝」。
    useStore.getState().removeSchedule(target.id);
    await respondScheduleChange(card.id, false);
    const done = useStore.getState().messages.find((m) => m.id === card.id)!;
    expect(done.scheduleRequest?.status).toBe("denied");
    expect(done.scheduleRequest?.summarySnapshot).toContain("每两小时巡检代理健康");
    expect(done.scheduleRequest?.summarySnapshot).not.toContain(target.id);
  });

  // review round-6 M-2(meta-review 实证):granted 共享翻牌块的
  // decisionSnapshot 求值在 removeSchedule **之后** —— 批准即删除,
  // helper 的 live 查找必然落空,恒回落创建时快照;而目标存在性已由
  // 上方的存在性检查确认,决策时 live 版本(函数顶部求值的 summary,
  // 与 host 回合同源)才是 F-1 承诺的「决策时版本」。生产触发:挂起
  // 期间切 locale(i18n 模板随语言变)/ 未来 prompt 编辑入口 —— 终态
  // 行与紧随的 host banner 一文一名自相矛盾。修:granted 块直接写回
  // summary。store 尚无 prompt 编辑 action,测试用 setState 直接模拟。
  it("granted remove:挂起期间目标 prompt 变化,终态快照是决策时 live 版本(与 host banner 同源)", async () => {
    useStore.getState().addSchedule({
      prompt: "旧名巡检",
      kind: "interval",
      intervalMinutes: 30,
      enabled: true,
    });
    const target = useStore.getState().schedules[0]!;
    await handleScheduleChangeRequest({
      change_id: "sc_rm_live",
      conversation_id: "conv-1",
      action: "remove",
      schedule_id: target.id,
    });
    const card = firstCard()!;
    // 创建时快照是旧名;挂起期间任务 prompt 变化。
    useStore.setState({ schedules: [{ ...target, prompt: "新名巡检" }] });
    await respondScheduleChange(card.id, true);
    const done = useStore.getState().messages.find((m) => m.id === card.id)!;
    expect(done.scheduleRequest?.status).toBe("granted");
    expect(useStore.getState().schedules).toEqual([]); // 批准已删
    // 修复前:decisionSnapshot 在 removeSchedule 之后求值,恒回落创建时
    // 快照(旧名);修复后:与 host 回合同源的决策时 live(新名)。
    expect(done.scheduleRequest?.summarySnapshot).toContain("新名巡检");
    expect(done.scheduleRequest?.summarySnapshot).not.toContain("旧名巡检");
  });

  it("superseded 卡保留创建时快照(同指纹重发不丢可读摘要)", async () => {
    useStore.getState().addSchedule({
      prompt: "巡检",
      kind: "interval",
      intervalMinutes: 30,
      enabled: true,
    });
    const target = useStore.getState().schedules[0]!;
    const evt = {
      change_id: "sc_sup_1",
      conversation_id: "conv-1",
      action: "remove" as const,
      schedule_id: target.id,
    };
    await handleScheduleChangeRequest(evt);
    await handleScheduleChangeRequest({ ...evt, change_id: "sc_sup_2" });
    const old = useStore.getState().messages.find(
      (m) => m.scheduleRequest?.status === "superseded",
    )!;
    expect(old.scheduleRequest?.summarySnapshot).toContain("巡检");
  });

  it("granted set_enabled(跑满重置):快照是 reset 增强版(与 host 回合一致)", async () => {
    useStore.getState().addSchedule({
      prompt: "旧任务",
      kind: "interval",
      intervalMinutes: 30,
      enabled: true,
      maxRuns: 2,
    });
    const target = useStore.getState().schedules[0]!;
    useStore.getState().recordScheduleRun(target.id, 1000);
    useStore.getState().recordScheduleRun(target.id, 2000);
    await handleScheduleChangeRequest({
      change_id: "sc_se_snap",
      conversation_id: "conv-1",
      action: "set_enabled",
      schedule_id: target.id,
      enabled: true,
    });
    const card = firstCard()!;
    await respondScheduleChange(card.id, true);
    const done = useStore.getState().messages.find((m) => m.id === card.id)!;
    expect(done.scheduleRequest?.summarySnapshot).toContain("重置");
    expect(done.scheduleRequest?.summarySnapshot).toContain("旧任务");
  });

  // 2026-10-23 #129(item 97):busyPolicy="drop" 下确认回合被丢弃,但变更
  // 本体已生效 —— 此前完全静默,现在补一条 info 说明「已生效,未能自动确认」。
  it("回合在跑时批准:变更生效,确认回合丢弃但给 info 提示(不再静默)", async () => {
    const infoSpy = vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setLLMStreaming(true); // 另一个回合在跑
    await handleScheduleChangeRequest(ADD_EVT);
    await respondScheduleChange(firstCard()!.id, true);
    await vi.waitFor(() =>
      expect(infoSpy).toHaveBeenCalledWith(
        expect.stringContaining("变更已生效;当前有回合在跑,未能自动让 AI 确认"),
      ),
    );
    // 变更本体照常落 store(只有「请 AI 确认」这一句丢了)。
    expect(useStore.getState().schedules).toHaveLength(1);
    expect(runAgentMock).not.toHaveBeenCalled();
  });
});
