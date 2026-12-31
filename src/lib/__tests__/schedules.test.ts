import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { useStore, type ScheduledTask } from "../store";
import { useAuth, type EntitlementSnapshot } from "../auth";

vi.mock("../llm", () => ({
  runAgent: vi.fn(),
}));
import { runAgent } from "../llm";
import { isDue, parseDailyTime, fireDueSchedules, initSchedules } from "../schedules";
import { truncateToUtf8Bytes } from "../userInputGuard";
import { setTestLocale } from "../../test/setup";

const mockRunAgent = vi.mocked(runAgent);

function task(over: Partial<ScheduledTask>): ScheduledTask {
  return {
    id: "sch_1",
    prompt: "检查一下构建",
    kind: "interval",
    intervalMinutes: 10,
    enabled: true,
    createdAt: 1_000_000,
    ...over,
  };
}

/** 已登录 + 付费 active 的 snapshot —— F1 预检(canFireNow)通过态。
 *  默认 provider 是内置 "yunhou"(store v28 默认),付费门也要过。 */
function paidSnapshot(): EntitlementSnapshot {
  return {
    user_id: "u1",
    provider: "wechat",
    nickname: null,
    email: null,
    plan: "monthly",
    status: "active",
    has_access: true,
    trial_started_at: null,
    trial_expires_at: null,
    subscription_expires_at: new Date(Date.now() + 30 * 86_400_000).toISOString(),
    verified_at: new Date().toISOString(),
  };
}

describe("isDue", () => {
  it("interval:到期 / 未到期 / lastRunAt 缺省回退 createdAt", () => {
    const t = task({});
    // createdAt=1_000_000,now 差 11 分钟 > 10 → due
    expect(isDue(t, 1_000_000 + 11 * 60_000)).toBe(true);
    expect(isDue(t, 1_000_000 + 9 * 60_000)).toBe(false);
    // 有 lastRunAt 时以它为准
    const t2 = task({ lastRunAt: 1_000_000 + 5 * 60_000 });
    expect(isDue(t2, 1_000_000 + 9 * 60_000)).toBe(false);
    expect(isDue(t2, 1_000_000 + 15 * 60_000)).toBe(true);
  });

  it("interval:恰等边界(now - base === interval*60_000)→ due(F5)", () => {
    const t = task({});
    expect(isDue(t, 1_000_000 + 10 * 60_000)).toBe(true);
    // 差 1ms 不到边界 → 不 due
    expect(isDue(t, 1_000_000 + 10 * 60_000 - 1)).toBe(false);
  });

  it("interval:disabled 或 intervalMinutes < 1 永不 due", () => {
    expect(isDue(task({ enabled: false }), 9_999_999_999)).toBe(false);
    expect(isDue(task({ intervalMinutes: 0 }), 9_999_999_999)).toBe(false);
  });

  it("interval:同版本 rehydrate 脏字段(字符串 intervalMinutes / 脏真值 enabled)fail-closed(R5-K1)", () => {
    // 同版本 rehydrate 走 merge 浅合并不过 migrate,脏 payload 直接进
    // store:「"30" < 1」强转不拦截会照常 fire,脏真值 enabled 也会通过。
    // 判定与 migrate 滤器(store.ts R4-J2)同款条件,UI 显示「已失效」
    // 的任务不得消耗配额。
    expect(
      isDue(
        task({ intervalMinutes: "30" as unknown as number }),
        9_999_999_999,
      ),
    ).toBe(false);
    expect(
      isDue(task({ enabled: "yes" as unknown as boolean }), 9_999_999_999),
    ).toBe(false);
    // 对照:合法值不受影响
    expect(isDue(task({}), 1_000_000 + 11 * 60_000)).toBe(true);
  });

  it("interval:intervalMinutes 为 NaN → 不 due(R6 自 R5-K1 拆出)", () => {
    // 注意:本用例【无法独立验红】—— 即使删掉 !Number.isFinite 守卫,
    // 「NaN < 1」为 false 会落到 due 比较,而「now - base >= NaN * 60_000」
    // 对 NaN 恒为 false,结果仍是不 due。真正给守卫验红的是 R5-K1 用例的
    // "30" 字符串 leg(「"30" < 1」强转不拦截,删守卫即 fire → 红)。
    // 保留此 leg 只为锁「NaN 不 fire」的行为契约,单独成 it 避免
    // 「R5-K1 每条断言都独立验红」的误读。
    expect(
      isDue(
        task({ intervalMinutes: Number.NaN }),
        9_999_999_999,
      ),
    ).toBe(false);
  });

  it("daily:今天时刻未到 → false;已过且今天没跑过 → true;跑过 → false;跨天(lastRunAt 昨天)→ true", () => {
    // 固定锚点:2026-09-02 本地 12:00
    const noon = new Date(2026, 8, 2, 12, 0, 0).getTime();
    const morning = new Date(2026, 8, 2, 8, 0, 0).getTime();
    const t = task({ kind: "daily", dailyTime: "09:30", intervalMinutes: undefined });
    expect(isDue(t, morning)).toBe(false); // 今天 09:30 还没到
    expect(isDue(t, noon)).toBe(true); // 已过且从未跑
    const ranToday = task({
      kind: "daily", dailyTime: "09:30", intervalMinutes: undefined,
      lastRunAt: new Date(2026, 8, 2, 10, 0, 0).getTime(),
    });
    expect(isDue(ranToday, noon)).toBe(false); // 今天 09:30 之后跑过
    const ranYesterday = task({
      kind: "daily", dailyTime: "09:30", intervalMinutes: undefined,
      lastRunAt: new Date(2026, 8, 1, 10, 0, 0).getTime(),
    });
    expect(isDue(ranYesterday, noon)).toBe(true); // 昨天跑的,今天还没跑
  });

  it("daily:lastRunAt 在今天但早于 target 时刻 → 当天仍 due(F5)", () => {
    // lastRunAt = 今天 08:00,target 09:30 —— 今天跑过但跑在目标时刻
    // 之前(例如 F10 的 createdAt 初始化),不算「今天的 09:30 已跑」。
    const noon = new Date(2026, 8, 2, 12, 0, 0).getTime();
    const t = task({
      kind: "daily", dailyTime: "09:30", intervalMinutes: undefined,
      lastRunAt: new Date(2026, 8, 2, 8, 0, 0).getTime(),
    });
    expect(isDue(t, noon)).toBe(true);
  });

  it("daily:lastRunAt 恰好等于今日 target 时刻 → 不 due(< 严格,R6,与 interval 恰等边界对称)", () => {
    // 恰在 target 时刻(今天 09:30:00.000)跑过 —— 「今天已跑」含边界,
    // 与 interval 的恰等边界用例(now - base === interval → due)对称:
    // 那边恰等算 due,这边恰等算已跑。
    const noon = new Date(2026, 8, 2, 12, 0, 0).getTime();
    const t = task({
      kind: "daily", dailyTime: "09:30", intervalMinutes: undefined,
      lastRunAt: new Date(2026, 8, 2, 9, 30, 0).getTime(),
    });
    expect(isDue(t, noon)).toBe(false);
    // 差 1ms 在 target 之前 → 仍 due(锁边界方向,防 <= 写反)
    const justBefore = task({
      kind: "daily", dailyTime: "09:30", intervalMinutes: undefined,
      lastRunAt: new Date(2026, 8, 2, 9, 30, 0).getTime() - 1,
    });
    expect(isDue(justBefore, noon)).toBe(true);
  });

  it("daily:dailyTime 非法 → false", () => {
    expect(isDue(task({ kind: "daily", dailyTime: "abc" }), 9_999_999_999)).toBe(false);
  });

  it("daily:dailyTime 越界(25:00 / 9:99)→ false(F6,与表单层对齐)", () => {
    // 「25:00」:正则过但 hour 越界 —— 不修会被 setHours 进位成次日 01:00,
    // 变成「永不 due」的僵尸任务;「9:99」会被解释成 10:39。
    expect(isDue(task({ kind: "daily", dailyTime: "25:00" }), 9_999_999_999)).toBe(false);
    expect(isDue(task({ kind: "daily", dailyTime: "9:99" }), 9_999_999_999)).toBe(false);
    // 边界合法值不受影响(no=12:00 时 11:59 已过 → due)
    const noon = new Date(2026, 8, 2, 12, 0, 0).getTime();
    expect(isDue(task({ kind: "daily", dailyTime: "11:59", intervalMinutes: undefined }), noon)).toBe(true);
  });

  it("maxRuns:脏值(字符串 / NaN / 0)fail-closed → false;合法值不影响 due 判定(v41)", () => {
    const due11 = 1_000_000 + 11 * 60_000;
    // 脏 maxRuns fail-closed(R5-K1 同款)—— 「"10" < 1」强转不拦截
    // 会照常 fire;NaN / 0 同理。同版本 rehydrate 不过 migrate,脏
    // payload 直接进 store。
    expect(
      isDue(task({ maxRuns: "10" as unknown as number }), due11),
    ).toBe(false);
    expect(isDue(task({ maxRuns: Number.NaN }), due11)).toBe(false);
    expect(isDue(task({ maxRuns: 0 }), due11)).toBe(false);
    // 合法 maxRuns 不影响 due 判定 —— 「跑满」由 recordScheduleRun
    // 置 enabled=false 表达,不由 isDue 判 runCount。
    expect(isDue(task({ maxRuns: 3 }), due11)).toBe(true);
    // runCount 已达上限但 enabled 仍为 true 的中间态(如外部直接
    // setState)isDue 不挡 —— 正常路径由「跑满自动停用 + 重新启用
    // 重置 runCount」(setScheduleEnabled)保证,锁此语义。
    expect(isDue(task({ maxRuns: 3, runCount: 3 }), due11)).toBe(true);
  });
});

describe("parseDailyTime(R2-G12,范围校验分支的纯函数覆盖)", () => {
  // jsdom/浏览器对 type="time" 非法值归一为空串,组件层走不到范围分支;
  // 范围校验的真实消费方是调度器(脏持久化 dailyTime),这里锁纯函数。
  it("合法 HH:mm → {hour, minute};越界 / 非法形态 → null", () => {
    expect(parseDailyTime("09:30")).toEqual({ hour: 9, minute: 30 });
    expect(parseDailyTime("0:00")).toEqual({ hour: 0, minute: 0 });
    expect(parseDailyTime("23:59")).toEqual({ hour: 23, minute: 59 });
    expect(parseDailyTime("25:00")).toBeNull(); // hour 越界
    expect(parseDailyTime("9:99")).toBeNull(); // minute 越界
    expect(parseDailyTime("24:00")).toBeNull();
    expect(parseDailyTime("")).toBeNull();
    expect(parseDailyTime("abc")).toBeNull();
    expect(parseDailyTime("9:5")).toBeNull(); // 单位数分钟不合 HH:mm
  });
});

describe("fireDueSchedules", () => {
  beforeEach(() => {
    mockRunAgent.mockReset();
    // R2-G7:BYOK 用例会改 llm.provider / G1 用例会翻 codingMode,
    // beforeEach 必须还原,防用例间泄漏。
    useStore.setState((s) => ({
      schedules: [],
      messages: [],
      llm: { ...s.llm, provider: "yunhou" },
      codingMode: false,
    }));
    // F1:预检默认走「已落定 + 已登录 + 付费」通过态(store 默认
    // provider 是内置 yunhou,付费门也要过)。
    useAuth.setState({
      snapshot: paidSnapshot(),
      settled: true,
      requestSettingsOpen: false,
    });
  });

  it("due 任务以 host kind 调 runAgent,并推进 lastRunAt", async () => {
    mockRunAgent.mockResolvedValue("started");
    const t = task({});
    useStore.setState({ schedules: [t] });
    const now = t.createdAt + 11 * 60_000;
    await fireDueSchedules(now);
    // 2026-09-07(review round-2 E3):fire 路径补 displayText —— banner
    // 此前全文回显 prompt(最长 32KB),现在只显示一句截断事实;wire
    // (userText)全文不变。
    expect(mockRunAgent).toHaveBeenCalledWith({
      userText: "检查一下构建",
      displayText: "定时任务触发:「检查一下构建」",
      messageKind: "host",
      // 2026-09-29(复审 #3):定时触发是用户点名的执行请求,mustReply
      // 置 true(Rust 确认静默后纠偏重试一次)。
      mustReply: true,
      agentTargetOverride: null,
    });
    expect(useStore.getState().schedules[0]!.lastRunAt).toBe(now);
    // 2026-09-03 review:started 是【唯一】计数路径(recordScheduleRun)
    expect(useStore.getState().schedules[0]!.runCount).toBe(1);
  });

  it("fire displayText 的 prompt 超 40 code point 截断(与审批卡摘要同尺)", async () => {
    mockRunAgent.mockResolvedValue("started");
    const long = "巡".repeat(50);
    const t = task({ prompt: long });
    useStore.setState({ schedules: [t] });
    const now = t.createdAt + 11 * 60_000;
    await fireDueSchedules(now);
    expect(mockRunAgent).toHaveBeenCalledWith({
      userText: long, // wire 全文不变
      displayText: `定时任务触发:「${"巡".repeat(40)}…」`,
      messageKind: "host",
      // 2026-09-29(复审 #3):定时触发是用户点名的执行请求,mustReply
      // 置 true(Rust 确认静默后纠偏重试一次)。
      mustReply: true,
      agentTargetOverride: null,
    });
  });

  it("en locale:fire displayText 走英文 key", async () => {
    setTestLocale("en");
    mockRunAgent.mockResolvedValue("started");
    const t = task({});
    useStore.setState({ schedules: [t] });
    const now = t.createdAt + 11 * 60_000;
    await fireDueSchedules(now);
    const arg = mockRunAgent.mock.calls[0]![0] as { displayText?: string };
    expect(arg.displayText).toContain("Scheduled task ran");
    expect(arg.displayText).not.toContain("定时任务触发");
  });

  it("未到期 / disabled 不触发", async () => {
    useStore.setState({
      schedules: [task({}), task({ id: "sch_2", enabled: false })],
    });
    await fireDueSchedules(1_000_000 + 60_000); // 差 1 分钟,未到期
    expect(mockRunAgent).not.toHaveBeenCalled();
  });

  it('runAgent 返回 "busy" 不推进 lastRunAt,下一 tick 可重试(F2)', async () => {
    mockRunAgent
      .mockResolvedValueOnce("busy")
      .mockResolvedValueOnce("started");
    const t = task({});
    useStore.setState({ schedules: [t] });
    const now = t.createdAt + 11 * 60_000;
    await fireDueSchedules(now);
    expect(mockRunAgent).toHaveBeenCalledTimes(1);
    // busy = 有回合在途,本轮跳过 —— lastRunAt 不动,下一 tick 仍 due
    expect(useStore.getState().schedules[0]!.lastRunAt).toBeUndefined();
    await fireDueSchedules(now);
    expect(mockRunAgent).toHaveBeenCalledTimes(2);
    expect(useStore.getState().schedules[0]!.lastRunAt).toBe(now);
  });

  it("await 窗口内重入(focus/tick 再次 fire)→ in-flight 任务跳过,不重复起回合(F2)", async () => {
    let resolveFire!: (v: "started") => void;
    mockRunAgent.mockImplementation(
      () => new Promise<"started">((r) => { resolveFire = r; }),
    );
    const t = task({});
    useStore.setState({ schedules: [t] });
    const now = t.createdAt + 11 * 60_000;
    const p1 = fireDueSchedules(now);
    // 第一次 fire 已挂起在 await runAgent;此刻第二次进入(tick/focus)
    await fireDueSchedules(now);
    expect(mockRunAgent).toHaveBeenCalledTimes(1); // 不重入
    resolveFire("started");
    await p1;
    expect(useStore.getState().schedules[0]!.lastRunAt).toBe(now);
  });

  it("前置不满足(未登录)→ 静默跳过:不调 runAgent、无消息/Settings 副作用、lastRunAt 推进(F1)", async () => {
    useAuth.setState({ snapshot: null, settled: true });
    mockRunAgent.mockResolvedValue("started");
    const t = task({});
    useStore.setState({ schedules: [t] });
    const now = t.createdAt + 11 * 60_000;
    await fireDueSchedules(now);
    expect(mockRunAgent).not.toHaveBeenCalled(); // 未发起 llm_chat
    expect(useStore.getState().messages).toEqual([]); // 不写消息
    expect(useAuth.getState().requestSettingsOpen).toBe(false); // 不弹 Settings
    expect(useStore.getState().schedules[0]!.lastRunAt).toBe(now); // 照推进
    // 2026-09-03 review:skip 从未触达 LLM —— 不烧 runCount、不动 enabled
    expect(useStore.getState().schedules[0]!.runCount).toBeUndefined();
    expect(useStore.getState().schedules[0]!.enabled).toBe(true);
  });

  it("maxRuns=1 + precheck-skip → 不停用不烧 runCount;恢复付费后仍能真实发起(2026-09-03 review)", async () => {
    // 回归锁:旧实现 skip 走 recordScheduleRun,订阅过期期间一次 skip
    // 就把 maxRuns=1 的任务跑满自动停用 —— 用户一次没跑任务就静默死了。
    useAuth.setState({ snapshot: null, settled: true });
    mockRunAgent.mockResolvedValue("started");
    const t = task({ maxRuns: 1 });
    useStore.setState({ schedules: [t] });
    const now = t.createdAt + 11 * 60_000;
    await fireDueSchedules(now);
    expect(mockRunAgent).not.toHaveBeenCalled();
    const s = useStore.getState().schedules[0]!;
    expect(s.lastRunAt).toBe(now); // 防 hammer 推进语义不变
    expect(s.runCount).toBeUndefined(); // 不计数
    expect(s.enabled).toBe(true); // 不被跑满判定误停
    // 恢复登录 + 拨回 lastRunAt 再次 due → 真实发起并计数(跑满停用)
    useAuth.setState({ snapshot: paidSnapshot(), settled: true });
    useStore.getState().advanceScheduleLastRun("sch_1", now - 11 * 60_000);
    await fireDueSchedules(now);
    expect(mockRunAgent).toHaveBeenCalledTimes(1);
    expect(useStore.getState().schedules[0]!.runCount).toBe(1);
    expect(useStore.getState().schedules[0]!.enabled).toBe(false); // 跑满自动停
  });

  it("auth 未落定(settled=false,boot refresh 在飞)→ 不 fire 也不推进,下 tick 重判(F1 boot 竞态)", async () => {
    useAuth.setState({ snapshot: null, settled: false });
    mockRunAgent.mockResolvedValue("started");
    const t = task({});
    useStore.setState({ schedules: [t] });
    const now = t.createdAt + 11 * 60_000;
    await fireDueSchedules(now);
    expect(mockRunAgent).not.toHaveBeenCalled();
    // 不按「未登录」吞掉:lastRunAt 不动,任务仍 due
    expect(useStore.getState().schedules[0]!.lastRunAt).toBeUndefined();
    // 落定(已登录)后下一 tick 正常 fire
    useAuth.setState({ snapshot: paidSnapshot(), settled: true });
    await fireDueSchedules(now);
    expect(mockRunAgent).toHaveBeenCalledTimes(1);
    expect(useStore.getState().schedules[0]!.lastRunAt).toBe(now);
  });

  it("前置不满足（试用到期/订阅过期）→ 无论内置模型还是 BYOK 均静默跳过并推进 lastRunAt", async () => {
    const expired = {
      ...paidSnapshot(),
      status: "expired" as const,
      has_access: false,
    };
    useAuth.setState({ snapshot: expired });
    mockRunAgent.mockResolvedValue("started");
    const t = task({});
    useStore.setState({ schedules: [t] });
    const now = t.createdAt + 11 * 60_000;
    await fireDueSchedules(now);
    expect(mockRunAgent).not.toHaveBeenCalled(); // 内置 + 无付费 → 跳过
    expect(useStore.getState().schedules[0]!.lastRunAt).toBe(now);

    // 桌面 Chat 统一付费/7天试用门禁：过期后 BYOK 同样静默跳过
    useStore.setState((s) => ({
      llm: { ...s.llm, provider: "openai-compatible" },
      schedules: [task({ lastRunAt: undefined })],
    }));
    await fireDueSchedules(now);
    expect(mockRunAgent).not.toHaveBeenCalled();
    expect(useStore.getState().schedules[0]!.lastRunAt).toBe(now);
  });

  it("BYOK + codingMode 开启 + 订阅过期 → 静默跳过，有效试用期正常 fire", async () => {
    const expired = {
      ...paidSnapshot(),
      status: "expired" as const,
      has_access: false,
    };
    useAuth.setState({ snapshot: expired });
    useStore.setState((s) => ({
      llm: { ...s.llm, provider: "openai-compatible" }, // BYOK
      codingMode: true,
    }));
    mockRunAgent.mockResolvedValue("started");
    const t = task({});
    useStore.setState({ schedules: [t] });
    const now = t.createdAt + 11 * 60_000;
    await fireDueSchedules(now);
    expect(mockRunAgent).not.toHaveBeenCalled();
    expect(useStore.getState().schedules[0]!.lastRunAt).toBe(now);

    useAuth.setState({ snapshot: paidSnapshot() });
    useStore.setState({ schedules: [task({ lastRunAt: undefined })] });
    await fireDueSchedules(now);
    expect(mockRunAgent).toHaveBeenCalledTimes(1);
    expect(useStore.getState().schedules[0]!.lastRunAt).toBe(now);
  });

  it('runAgent 返回 "failed"(llm_chat 前置拒绝)→ 不抛出,lastRunAt 推进(F14)', async () => {
    // 「runAgent 不 reject」仅限 llm_chat 前置拒绝路径(自身 catch 转
    // banner 后返回 "failed");llmNewConversation 失败会真实 rethrow
    // (llm.ts:99-106),见下一条 mockRejectedValueOnce 用例(R3-H4)。
    mockRunAgent.mockResolvedValue("failed");
    const t = task({});
    useStore.setState({ schedules: [t] });
    const now = t.createdAt + 11 * 60_000;
    await expect(fireDueSchedules(now)).resolves.toBeUndefined();
    expect(useStore.getState().schedules[0]!.lastRunAt).toBe(now);
    // 2026-09-03 review:failed(前置拒绝,未触达 LLM)不烧 runCount、
    // 不动 enabled —— advanceScheduleLastRun 只推进。
    expect(useStore.getState().schedules[0]!.runCount).toBeUndefined();
    expect(useStore.getState().schedules[0]!.enabled).toBe(true);
  });

  it("runAgent reject(llmNewConversation 失败的真实 rethrow)→ resolves、lastRunAt 照推进、console.warn(R3-H4/R2-G4)", async () => {
    // llm.ts:99-106:建会话失败(IPC 断线 / entitlement 拒绝)复位
    // streaming 后 rethrow —— catch 分支按 failed 同款处理:推进
    // lastRunAt 防 hammer,不抛出(60s tick 的 void 调用不能变
    // unhandled rejection)。
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      mockRunAgent.mockRejectedValueOnce(new Error("ipc down"));
      const t = task({});
      useStore.setState({ schedules: [t] });
      const now = t.createdAt + 11 * 60_000;
      await expect(fireDueSchedules(now)).resolves.toBeUndefined();
      expect(useStore.getState().schedules[0]!.lastRunAt).toBe(now);
      // 2026-09-03 review:catch-reject 与 failed 同款 —— 只推进不计数。
      expect(useStore.getState().schedules[0]!.runCount).toBeUndefined();
      expect(useStore.getState().schedules[0]!.enabled).toBe(true);
      expect(warn).toHaveBeenCalledWith(
        "[schedules] fire failed",
        expect.any(Error),
      );
    } finally {
      warn.mockRestore();
    }
  });

  it("单趟多 due 任务循环:第一个 started 推进、第二个 busy 不推进,按列表序各调一次(R3-H5)", async () => {
    mockRunAgent
      .mockResolvedValueOnce("started")
      .mockResolvedValueOnce("busy");
    const t1 = task({});
    const t2 = task({ id: "sch_2", prompt: "第二个任务" });
    useStore.setState({ schedules: [t1, t2] });
    const now = t1.createdAt + 11 * 60_000;
    await fireDueSchedules(now);
    expect(mockRunAgent).toHaveBeenCalledTimes(2);
    expect(mockRunAgent.mock.calls[0]![0]).toEqual({
      userText: "检查一下构建",
      displayText: "定时任务触发:「检查一下构建」",
      messageKind: "host",
      // 2026-09-29(复审 #3):定时触发是用户点名的执行请求,mustReply
      // 置 true(Rust 确认静默后纠偏重试一次)。
      mustReply: true,
      agentTargetOverride: null,
    });
    expect(mockRunAgent.mock.calls[1]![0]).toEqual({
      userText: "第二个任务",
      displayText: "定时任务触发:「第二个任务」",
      messageKind: "host",
      // 2026-09-29(复审 #3):定时触发是用户点名的执行请求,mustReply
      // 置 true(Rust 确认静默后纠偏重试一次)。
      mustReply: true,
      agentTargetOverride: null,
    });
    const [s1, s2] = useStore.getState().schedules;
    expect(s1!.lastRunAt).toBe(now); // started → 推进
    expect(s2!.lastRunAt).toBeUndefined(); // busy → 不推进,下 tick 重试
  });

  it("入口 due 快照跨 await 失效:await 期间禁用后续任务 → 重读 live store 跳过,不 fire(R3-H3)", async () => {
    // 第一个任务挂起在 await runAgent 期间,用户禁用了第二个任务 ——
    // 快照里的旧副本仍 due,fire 前必须按 id 重读 store 拦下。
    let resolveFirst!: (v: "started") => void;
    mockRunAgent.mockImplementation(
      () => new Promise<"started">((r) => { resolveFirst = r; }),
    );
    const t1 = task({});
    const t2 = task({ id: "sch_2", prompt: "第二个任务" });
    useStore.setState({ schedules: [t1, t2] });
    const now = t1.createdAt + 11 * 60_000;
    const p = fireDueSchedules(now);
    // t1 挂起中;此刻禁用 t2
    useStore.getState().setScheduleEnabled("sch_2", false);
    resolveFirst("started");
    await p;
    expect(mockRunAgent).toHaveBeenCalledTimes(1); // t2 未 fire
    expect(useStore.getState().schedules[0]!.lastRunAt).toBe(now); // t1 照推进
    expect(useStore.getState().schedules[1]!.lastRunAt).toBeUndefined(); // t2 不推进
  });

  it("入口 due 快照跨 await 失效:await 期间删除后续任务 → 重读 live store 跳过,不 fire 不抛(R5-K7)", async () => {
    // R3-H3 只覆盖了「禁用」路径;「删除」是同一守卫的另一分支(live
    // find 返回 undefined)。删除后任务不存在,无从推进 lastRunAt。
    let resolveFirst!: (v: "started") => void;
    mockRunAgent.mockImplementation(
      () => new Promise<"started">((r) => { resolveFirst = r; }),
    );
    const t1 = task({});
    const t2 = task({ id: "sch_2", prompt: "第二个任务" });
    useStore.setState({ schedules: [t1, t2] });
    const now = t1.createdAt + 11 * 60_000;
    const p = fireDueSchedules(now);
    // t1 挂起中;此刻删除 t2
    useStore.getState().removeSchedule("sch_2");
    resolveFirst("started");
    await expect(p).resolves.toBeUndefined();
    expect(mockRunAgent).toHaveBeenCalledTimes(1); // t2 未 fire
    expect(useStore.getState().schedules).toHaveLength(1);
    expect(useStore.getState().schedules[0]!.lastRunAt).toBe(now); // t1 照推进
  });
});

describe("initSchedules 生命周期(F4)", () => {
  // R2-G8:stop 统一在 afterEach 兜底 —— 断言失败中途抛出时 stop 仍会
  // 执行,不会把 timer/listener 泄漏给后续用例造成级联误导。
  let stop: (() => void) | null = null;

  beforeEach(() => {
    vi.useFakeTimers();
    mockRunAgent.mockReset();
    mockRunAgent.mockResolvedValue("started");
    useAuth.setState({
      snapshot: paidSnapshot(),
      settled: true,
      requestSettingsOpen: false,
    });
    useStore.setState((s) => ({
      schedules: [],
      llm: { ...s.llm, provider: "yunhou" },
      codingMode: false,
    }));
  });
  afterEach(() => {
    stop?.();
    stop = null;
    vi.useRealTimers();
  });

  /** intervalMinutes=1 且 createdAt 在 1 分钟前:boot 即 due,之后每个
   *  60s tick 都 due(lastRunAt 推进后 60s ≥ 1min)。 */
  function seedDueTask() {
    const now = Date.now();
    useStore.setState({
      schedules: [task({ createdAt: now - 60_000, intervalMinutes: 1 })],
    });
  }

  it("init 立即做一次 due-check(到期任务 boot 即 fire)", async () => {
    seedDueTask();
    stop = initSchedules();
    await vi.advanceTimersByTimeAsync(0); // flush microtask
    expect(mockRunAgent).toHaveBeenCalledTimes(1);
  });

  it("60s tick 触发后续 due-check", async () => {
    seedDueTask();
    stop = initSchedules();
    await vi.advanceTimersByTimeAsync(0);
    expect(mockRunAgent).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(mockRunAgent).toHaveBeenCalledTimes(2);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(mockRunAgent).toHaveBeenCalledTimes(3);
  });

  it("stop 后 tick / focus / visibilitychange 不再触发(clearInterval + removeEventListener 生效)", async () => {
    seedDueTask();
    stop = initSchedules();
    await vi.advanceTimersByTimeAsync(0);
    expect(mockRunAgent).toHaveBeenCalledTimes(1);
    stop();
    stop = null;
    await vi.advanceTimersByTimeAsync(120_000);
    window.dispatchEvent(new Event("focus"));
    document.dispatchEvent(new Event("visibilitychange"));
    await vi.advanceTimersByTimeAsync(0);
    expect(mockRunAgent).toHaveBeenCalledTimes(1);
  });

  it("重复 init 幂等不叠加(第二次返回 noop stop)", async () => {
    seedDueTask();
    stop = initSchedules();
    initSchedules(); // 第二次:返回 noop,不重复挂 timer/listener
    await vi.advanceTimersByTimeAsync(0);
    expect(mockRunAgent).toHaveBeenCalledTimes(1); // 立即 due-check 只跑一次
    await vi.advanceTimersByTimeAsync(60_000);
    expect(mockRunAgent).toHaveBeenCalledTimes(2); // tick 不叠加
  });

  it("boot 立即 due-check 等 auth settled:未落定不吞任务,落定后立即 fire", async () => {
    // F1 boot 竞态:init 时 auth refresh 还在飞(settled=false)——
    // 立即 due-check 等 settled 再跑,不按「未登录」把到期任务吞掉。
    useAuth.setState({ snapshot: null, settled: false });
    seedDueTask();
    stop = initSchedules();
    await vi.advanceTimersByTimeAsync(0);
    expect(mockRunAgent).not.toHaveBeenCalled();
    useAuth.setState({ snapshot: paidSnapshot(), settled: true });
    await vi.advanceTimersByTimeAsync(0);
    expect(mockRunAgent).toHaveBeenCalledTimes(1);
  });

  it("stop→re-init 后旧代际的 settle 回调不再 fire(gen 代际守卫,R2-G9)", async () => {
    // StrictMode 双跑场景:旧代的 waitAuthSettled 订阅/定时器在 stop 后
    // 仍有界残留,settle 到达时旧代回调必须被 gen !== initGeneration
    // 拦下 —— 否则到期任务会被 fire 两次。
    useAuth.setState({ snapshot: null, settled: false });
    seedDueTask();
    const stop1 = initSchedules();
    stop1(); // 旧代卸载(installed=false)
    stop = initSchedules(); // 新代(initGeneration+1)
    await vi.advanceTimersByTimeAsync(0);
    expect(mockRunAgent).not.toHaveBeenCalled();
    // settle:两代的 waitAuthSettled 订阅都会 finish,但只有新代的
    // 回调能通过 gen 守卫触发 due-check —— 恰好 fire 一次。
    useAuth.setState({ snapshot: paidSnapshot(), settled: true });
    await vi.advanceTimersByTimeAsync(0);
    expect(mockRunAgent).toHaveBeenCalledTimes(1);
  });

  it("boot 等 auth settled 有 10s 兜底:超时也照跑 due-check(R2-G9)", async () => {
    useAuth.setState({ snapshot: null, settled: false });
    seedDueTask();
    stop = initSchedules();
    await vi.advanceTimersByTimeAsync(0);
    expect(mockRunAgent).not.toHaveBeenCalled(); // 仍在等 settled
    // 10s 兜底超时 → due-check 照跑;此刻 settled 仍 false → precheck
    // retry-later:不 fire 也不吞(lastRunAt 不推进)。
    await vi.advanceTimersByTimeAsync(10_000);
    expect(mockRunAgent).not.toHaveBeenCalled();
    expect(useStore.getState().schedules[0]!.lastRunAt).toBeUndefined();
    // 超时路径已消费等待(订阅注销):此刻再 settle 不再触发立即 fire
    // —— 若走的是订阅路径而非超时路径,settle 会立刻 fire。下一 60s
    // tick 才补上。
    useAuth.setState({ snapshot: paidSnapshot(), settled: true });
    await vi.advanceTimersByTimeAsync(0);
    expect(mockRunAgent).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(60_000);
    expect(mockRunAgent).toHaveBeenCalledTimes(1);
  });

  it.each(["focus", "visibilitychange"])(
    "%s 事件正向触发 due-check(installed 态,R2-G9/R3-H6)",
    async (evt) => {
      seedDueTask();
      stop = initSchedules();
      await vi.advanceTimersByTimeAsync(0);
      expect(mockRunAgent).toHaveBeenCalledTimes(1);
      // boot fire 已推进 lastRunAt;把 lastRunAt 拨回 1 分钟前让任务再次
      // due,然后 dispatch 事件 —— 不推进时钟(tick 不干扰),事件必须
      // 立即补查再 fire 一次。
      useStore.getState().recordScheduleRun("sch_1", Date.now() - 60_000);
      if (evt === "focus") {
        window.dispatchEvent(new Event("focus"));
      } else {
        document.dispatchEvent(new Event("visibilitychange"));
      }
      await vi.advanceTimersByTimeAsync(0);
      expect(mockRunAgent).toHaveBeenCalledTimes(2);
    },
  );
});

describe("store schedule CRUD", () => {
  beforeEach(() => useStore.setState({ schedules: [] }));

  it("addSchedule 生成 id/createdAt;removeSchedule 删除;setScheduleEnabled 翻开关;recordScheduleRun 写时间戳", () => {
    useStore.getState().addSchedule({
      prompt: "日报", kind: "daily", dailyTime: "09:00", enabled: true,
    });
    const added = useStore.getState().schedules[0]!;
    expect(added.id).toBeTruthy();
    expect(added.createdAt).toBeGreaterThan(0);
    // F10:daily 初始化 lastRunAt=createdAt(「从明天起生效」——创建当天
    // 时刻已过不立即 fire;createdAt 在当天时刻之前时该天仍 due)。
    expect(added.lastRunAt).toBe(added.createdAt);
    useStore.getState().setScheduleEnabled(added.id, false);
    expect(useStore.getState().schedules[0]!.enabled).toBe(false);
    useStore.getState().recordScheduleRun(added.id, 12345);
    expect(useStore.getState().schedules[0]!.lastRunAt).toBe(12345);
    useStore.getState().removeSchedule(added.id);
    expect(useStore.getState().schedules).toEqual([]);
  });

  it("addSchedule:interval 任务 lastRunAt 保持缺省(以 createdAt 为基准,F10 只改 daily)", () => {
    useStore.getState().addSchedule({
      prompt: "巡检", kind: "interval", intervalMinutes: 10, enabled: true,
    });
    const added = useStore.getState().schedules[0]!;
    expect(added.lastRunAt).toBeUndefined();
  });

  it("addSchedule:prompt trim 后截断 32 KiB(R4-J3,防撑爆 localStorage 配额)", () => {
    // 超大粘贴兜底 —— UI textarea 有 maxLength=32768,store 层再截一次
    // (直接调 action 的路径绕过 UI);前后空白 trim。
    useStore.getState().addSchedule({
      prompt: `  ${"x".repeat(40_000)}  `,
      kind: "interval", intervalMinutes: 10, enabled: true,
    });
    const added = useStore.getState().schedules[0]!;
    expect(added.prompt).toBe("x".repeat(32 * 1024));
    expect(added.prompt.length).toBe(32 * 1024);
  });

  // 孤代理(不配对的 surrogate code unit)判定:合法 emoji 是高低位成对的
  // 代理对,本身落在 \ud800-\udfff 区间内,不能简单按区间判负。
  const loneSurrogate =
    // eslint-disable-next-line no-control-regex
    /[\ud800-\udbff](?![\udc00-\udfff])|(?<![\ud800-\udbff])[\udc00-\udfff]/;

  it("addSchedule:全中文长 prompt 按 UTF-8 字节截断、无孤代理,与 guard 同一把尺(R5-K2)", () => {
    // 「存的就是会发的」:存储值必须 === truncateToUtf8Bytes(trim, 32KiB)
    // —— 旧 slice(0, 32*1024) 按 UTF-16 单元切,全中文 ≈96KiB 字节照存,
    // 每次 fire 被 guard 再截并推「已截断」噪音;骑 surrogate 切出的孤
    // 代理还会让 Rust serde 拒收,任务每周期静默失败。
    // 中间夹一个 emoji(落在截断边界内侧,应完整保留),让孤代理判定
    // 真实区分「合法代理对」与「孤代理」。
    const raw = `${"巡".repeat(10_000)}😀${"巡".repeat(20_000)}`;
    const expected = truncateToUtf8Bytes(raw, 32 * 1024);
    expect(expected.wasTruncated).toBe(true);
    expect(expected.text).toContain("😀"); // 边界内侧的 emoji 完整保留
    useStore.getState().addSchedule({
      prompt: `  ${raw}  `,
      kind: "interval", intervalMinutes: 10, enabled: true,
    });
    const added = useStore.getState().schedules[0]!;
    expect(added.prompt).toBe(expected.text); // 与 guard 同一把尺
    expect(new TextEncoder().encode(added.prompt).length).toBeLessThanOrEqual(
      32 * 1024,
    );
    expect(added.prompt).not.toMatch(loneSurrogate);
  });

  it("addSchedule:emoji 骑 32 KiB 边界 → 完整保留或完整丢弃,不切孤代理(R5-K2)", () => {
    // 32_767 个 ASCII(32_767 字节)+ emoji(4 字节 / 2 个 UTF-16 单元)
    // —— 旧 slice(0, 32*1024) 恰好切走 emoji 的高位代理,持久化孤代理。
    const raw = `${"x".repeat(32_767)}😀${"y".repeat(100)}`;
    useStore.getState().addSchedule({
      prompt: raw,
      kind: "interval", intervalMinutes: 10, enabled: true,
    });
    const added = useStore.getState().schedules[0]!;
    expect(added.prompt).toBe("x".repeat(32_767)); // emoji 完整丢弃
    expect(added.prompt).not.toMatch(loneSurrogate);
  });

  it("addSchedule:maxRuns 脏值丢字段不拒整条、合法保留;外部传 runCount 被丢弃(v41)", () => {
    const add = useStore.getState().addSchedule;
    type AddInput = Parameters<typeof add>[0];
    // 脏 maxRuns(字符串 "10" / 0 / NaN)→ 丢该字段,条目照常入列。
    add({ prompt: "a", kind: "interval", intervalMinutes: 1, enabled: true, maxRuns: "10" } as unknown as AddInput);
    add({ prompt: "b", kind: "interval", intervalMinutes: 1, enabled: true, maxRuns: 0 });
    add({ prompt: "c", kind: "interval", intervalMinutes: 1, enabled: true, maxRuns: Number.NaN });
    // 合法 maxRuns 保留。
    add({ prompt: "d", kind: "interval", intervalMinutes: 1, enabled: true, maxRuns: 5 });
    // 外部伪造 runCount(绕过 TS 签名 Omit)→ 丢弃,防「从未跑过 /
    // 已跑满」伪造。
    add({ prompt: "e", kind: "interval", intervalMinutes: 1, enabled: true, runCount: 99 } as unknown as AddInput);
    const list = useStore.getState().schedules;
    expect(list).toHaveLength(5);
    expect(list[0]!.maxRuns).toBeUndefined();
    expect(list[1]!.maxRuns).toBeUndefined();
    expect(list[2]!.maxRuns).toBeUndefined();
    expect(list[3]!.maxRuns).toBe(5);
    for (const s of list) expect(s.runCount).toBeUndefined();
  });

  it("recordScheduleRun:runCount 递增;达到 maxRuns 自动 enabled=false(记录保留);无 maxRuns 不停(v41)", () => {
    useStore.getState().addSchedule({
      prompt: "报时", kind: "interval", intervalMinutes: 1, enabled: true, maxRuns: 2,
    });
    const id = useStore.getState().schedules[0]!.id;
    useStore.getState().recordScheduleRun(id, 1000);
    let s = useStore.getState().schedules[0]!;
    expect(s.runCount).toBe(1); // undefined = 0 起
    expect(s.lastRunAt).toBe(1000); // 照常写
    expect(s.enabled).toBe(true); // 未达上限不停
    useStore.getState().recordScheduleRun(id, 2000);
    s = useStore.getState().schedules[0]!;
    expect(s.runCount).toBe(2);
    expect(s.enabled).toBe(false); // 跑满自动停用
    expect(s.lastRunAt).toBe(2000);
    expect(useStore.getState().schedules).toHaveLength(1); // 保留不删除
    // 无 maxRuns:runCount 照常递增,enabled 不动。
    useStore.getState().addSchedule({
      prompt: "不限", kind: "interval", intervalMinutes: 1, enabled: true,
    });
    const id2 = useStore.getState().schedules[1]!.id;
    useStore.getState().recordScheduleRun(id2, 3000);
    useStore.getState().recordScheduleRun(id2, 4000);
    const s2 = useStore.getState().schedules[1]!;
    expect(s2.runCount).toBe(2);
    expect(s2.enabled).toBe(true);
  });

  it("advanceScheduleLastRun:只动 lastRunAt,不碰 runCount / enabled / maxRuns(2026-09-03 review)", () => {
    useStore.getState().addSchedule({
      prompt: "报时", kind: "interval", intervalMinutes: 1, enabled: true, maxRuns: 2,
    });
    const id = useStore.getState().schedules[0]!.id;
    // 先真跑一次(runCount=1),再 advance —— advance 不得递增/重置 runCount。
    useStore.getState().recordScheduleRun(id, 1000);
    useStore.getState().advanceScheduleLastRun(id, 2000);
    let s = useStore.getState().schedules[0]!;
    expect(s.lastRunAt).toBe(2000);
    expect(s.runCount).toBe(1); // 不动
    expect(s.enabled).toBe(true);
    expect(s.maxRuns).toBe(2);
    // 从未跑过的任务 advance:runCount 保持缺省(不从无到有)。
    useStore.getState().addSchedule({
      prompt: "未跑", kind: "interval", intervalMinutes: 1, enabled: true, maxRuns: 1,
    });
    const id2 = useStore.getState().schedules[1]!.id;
    useStore.getState().advanceScheduleLastRun(id2, 3000);
    s = useStore.getState().schedules[1]!;
    expect(s.lastRunAt).toBe(3000);
    expect(s.runCount).toBeUndefined();
    expect(s.enabled).toBe(true);
  });

  it("setScheduleEnabled:跑满后重新启用 → runCount 重置 0(「再来 N 次」);未跑满启用不重置(v41)", () => {
    useStore.getState().addSchedule({
      prompt: "报时", kind: "interval", intervalMinutes: 1, enabled: true, maxRuns: 2,
    });
    const id = useStore.getState().schedules[0]!.id;
    // 未跑满(runCount=1 < 2)禁用再启用 → runCount 不动(继续累计)。
    useStore.getState().recordScheduleRun(id, 1000);
    useStore.getState().setScheduleEnabled(id, false);
    useStore.getState().setScheduleEnabled(id, true);
    expect(useStore.getState().schedules[0]!.runCount).toBe(1);
    expect(useStore.getState().schedules[0]!.enabled).toBe(true);
    // 跑满(runCount=2,recordScheduleRun 自动停用)→ 重新启用 =
    // 再来一轮:enabled=true 且 runCount 重置 0(否则刚启用就被跑满
    // 判定立即再停用,永不 due)。
    useStore.getState().recordScheduleRun(id, 2000);
    expect(useStore.getState().schedules[0]!.enabled).toBe(false);
    useStore.getState().setScheduleEnabled(id, true);
    const s = useStore.getState().schedules[0]!;
    expect(s.enabled).toBe(true);
    expect(s.runCount).toBe(0);
  });

  it("migrate:v40 → v41 旧 schedules 条目(无 maxRuns/runCount)原样保留,无迁移行", () => {
    // 条目级可选字段天然缺省(同 v35 folderId / v36 inProgress / v40
    // customTitle 先例),migrate body 只加了注释、无对应迁移行 ——
    // 旧 payload 经 v40 既有滤器后逐字段原样通过。
    const migrate = (useStore.persist.getOptions() as {
      migrate?: (state: unknown, version: number) => Record<string, unknown>;
    }).migrate!;
    const v40Entry = {
      id: "sch_old",
      prompt: "旧任务",
      kind: "interval",
      intervalMinutes: 10,
      enabled: true,
      createdAt: 1_000_000,
    };
    const migrated = migrate({ schedules: [v40Entry] }, 40);
    const schedules = migrated.schedules as ScheduledTask[];
    expect(schedules).toHaveLength(1);
    expect(schedules[0]).toEqual(v40Entry);
    expect(schedules[0]!.maxRuns).toBeUndefined();
    expect(schedules[0]!.runCount).toBeUndefined();
  });
});
