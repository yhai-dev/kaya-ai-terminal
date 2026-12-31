import { describe, expect, it } from "vitest";
import { setTestLocale } from "../../test/setup";
import {
  hasInFlight, dispatchBlockReason, dispatchableNow, remoteDispatchBlockReason,
  buildDispatchPrompt, buildPerceivePrompt, MAX_ATTEMPTS,
  buildReflectPrompt, REFLECT_SETTLE_TIMEOUT_MS, buildReportPrompt,
  PEER_QUERY_TIMEOUT_MS,
} from "../handoffQueueCore";
import type { AgentTodo } from "../store";
import type { RunningAgentInfo } from "../runningAgents";
import { applyUserInputGuard } from "../userInputGuard";

const item = (over: Partial<AgentTodo>): AgentTodo => ({
  id: "t_1", title: "联调登录页", brief: "验收标准:登录成功跳转",
  target: { agentId: "kimi-code" },
  state: "pending", createdAt: 1000, attempts: 0,
  ...over,
});

const agent = (over: Partial<RunningAgentInfo>): RunningAgentInfo => ({
  paneId: "pane_1", agentId: "kimi-code", displayName: "Kimi Code",
  instanceId: "Kimi Code #1", instanceNumber: 1,
  state: "idle", excerpt: "", excerptSticky: false,
  options: [], seq: 1,
  ...over,
});

describe("hasInFlight", () => {
  it("只有 state===running 且同 pane 算 in-flight", () => {
    expect(hasInFlight([item({ state: "running", target: { agentId: "k", paneId: "p" } })], "p")).toBe(true);
    expect(hasInFlight([item({ state: "pending", target: { agentId: "k", paneId: "p" } })], "p")).toBe(false);
    expect(hasInFlight([item({ state: "failed", target: { agentId: "k", paneId: "p" } })], "p")).toBe(false);
    expect(hasInFlight([item({ state: "running", target: { agentId: "k", paneId: "p" } })], "q")).toBe(false);
    // running 但缺省 paneId(未绑定具体实例)不算占用该 pane
    expect(hasInFlight([item({ state: "running", target: { agentId: "k" } })], "p")).toBe(false);
  });
});

describe("dispatchBlockReason", () => {
  const okCtx = {
    codingMode: true, granted: true,
    inFlight: false, cooldownUntil: 0, now: 100_000,
  };
  it("全绿返回 null", () => expect(dispatchBlockReason(item({}), okCtx)).toBeNull());
  it("各闸分别拒绝", () => {
    expect(dispatchBlockReason(item({}), { ...okCtx, inFlight: true })).toBe("in_flight");
    expect(dispatchBlockReason(item({}), { ...okCtx, cooldownUntil: 200_000 })).toBe("cooldown");
    expect(dispatchBlockReason(item({}), { ...okCtx, granted: false })).toBe("no_grant");
    expect(dispatchBlockReason(item({}), { ...okCtx, codingMode: false })).toBe("coding_off");
    expect(dispatchBlockReason(item({ attempts: MAX_ATTEMPTS }), okCtx)).toBe("max_attempts");
  });
  it("非 pending 条目一律 not_pending(running/failed 都不可派发)", () => {
    expect(dispatchBlockReason(item({ state: "running" }), okCtx)).toBe("not_pending");
    expect(dispatchBlockReason(item({ state: "failed" }), okCtx)).toBe("not_pending");
  });
  it("not_pending 先于其它闸(非 pending 条目即使无其它阻塞也拒)", () => {
    expect(dispatchBlockReason(item({ state: "running" }), { ...okCtx, inFlight: true })).toBe("not_pending");
  });
});

describe("dispatchableNow", () => {
  it("有 paneId 直接可派发", () => {
    expect(dispatchableNow(item({ target: { agentId: "kimi-code", paneId: "pane_1" } }), [])).toBe(true);
  });
  it("缺省 paneId:存在同 agentId 的非 running 实例才可派发", () => {
    const noPane = item({ target: { agentId: "kimi-code" } });
    expect(dispatchableNow(noPane, [agent({ state: "idle" })])).toBe(true);
    expect(dispatchableNow(noPane, [agent({ state: "waiting" })])).toBe(true);
    expect(dispatchableNow(noPane, [agent({ state: "running" })])).toBe(false);
    expect(dispatchableNow(noPane, [])).toBe(false);
    expect(dispatchableNow(noPane, [agent({ agentId: "codex", state: "idle" })])).toBe(false);
  });
  it("未钉窗格的本机待办只因可用的本机实例显示为可派发", () => {
    const remote = agent({
      paneId: "remote:dev-b:t1",
      origin: { deviceId: "dev-b", deviceName: "公司 PC" },
      accessMode: "control",
      generation: "100:1",
    });
    expect(dispatchableNow(item({}), [remote])).toBe(false);
    expect(dispatchableNow(item({}), [remote, agent({ state: "running" })])).toBe(false);
    expect(dispatchableNow(item({}), [remote, agent({ state: "waiting" })])).toBe(true);
  });
  // 2026-10-16(Task 9 review minor④):远程条目查设备清单,与引擎
  // resolveDispatchGate 远程分支同口径(origin 设备 online ∧ agent 在
  // hello 清单)。
  describe("远程条目(deviceId, v2 节点协议)", () => {
    const remote = () => item({ target: { agentId: "kimi-code", deviceId: "dev-b" } });
    const remoteInst = (over: Partial<RunningAgentInfo> = {}) =>
      agent({
        paneId: "remote:dev-b:t1",
        state: "idle",
        origin: { deviceId: "dev-b", deviceName: "公司 PC" },
        generation: "g1",
        accessMode: "control",
        ...over,
      });
    const dev = (
      over: Partial<{ device_id: string; online: boolean; incompatible_version?: boolean }> = {},
    ) => ({
      device_id: "dev-b",
      online: true,
      incompatible_version: false,
      ...over,
    });
    it("设备 online + 兼容 + 有 control 远程实例 → 可派发", () => {
      expect(dispatchableNow(remote(), [remoteInst()], [dev()])).toBe(true);
    });
    it("设备离线 / 不兼容 / 未知设备 / 无匹配远程实例 / 仅 observe → 不可派发", () => {
      expect(dispatchableNow(remote(), [remoteInst()], [dev({ online: false })])).toBe(false);
      expect(dispatchableNow(remote(), [remoteInst()], [dev({ incompatible_version: true })])).toBe(false);
      expect(dispatchableNow(remote(), [remoteInst()], [dev({ device_id: "dev-x" })])).toBe(false);
      expect(dispatchableNow(remote(), [], [dev()])).toBe(false);
      expect(dispatchableNow(remote(), [remoteInst({ accessMode: "observe" })], [dev()])).toBe(false);
    });
    it("第三参缺省 = 空清单:远程条目恒不可派发(fail-closed,本机同 agentId 实例不算数)", () => {
      expect(dispatchableNow(remote(), [agent({ state: "idle" })])).toBe(false);
      expect(dispatchableNow(remote(), [])).toBe(false);
    });
    it("对账窗口内(link down ∧ 窗口内)不可派发;窗口过期且有 control 实例放行", () => {
      const down = (downSince?: number) =>
        item({
          target: { agentId: "kimi-code", deviceId: "dev-b" },
          remoteLink: { deviceId: "dev-b", linkState: "down", downSince },
        });
      expect(dispatchableNow(down(Date.now()), [remoteInst()], [dev()])).toBe(false);
      expect(dispatchableNow(down(Date.now() - PEER_QUERY_TIMEOUT_MS - 1), [remoteInst()], [dev()])).toBe(true);
      expect(dispatchableNow(down(undefined), [remoteInst()], [dev()])).toBe(false);
      expect(
        dispatchableNow(
          item({
            target: { agentId: "kimi-code", deviceId: "dev-b" },
            remoteLink: { deviceId: "dev-b", linkState: "up" },
          }),
          [remoteInst()],
          [dev()],
        ),
      ).toBe(true);
    });
  });
});

describe("remoteDispatchBlockReason", () => {
  const remote = (over: Partial<AgentTodo> = {}) =>
    item({ target: { agentId: "kimi-code", deviceId: "dev-b" }, ...over });
  const remoteInst = (over: Partial<RunningAgentInfo> = {}) =>
    agent({
      paneId: "remote:dev-b:t1",
      state: "idle",
      origin: { deviceId: "dev-b", deviceName: "公司 PC" },
      generation: "g1",
      accessMode: "control",
      ...over,
    });
  const dev = (
    over: Partial<{ device_id: string; online: boolean; incompatible_version?: boolean }> = {},
  ) => ({
    device_id: "dev-b",
    online: true,
    incompatible_version: false,
    ...over,
  });
  it("本地条目恒 null(无远程闸因概念)", () => {
    expect(remoteDispatchBlockReason(item({}), [], [])).toBeNull();
  });
  it("设备离线 / 不兼容 → device_offline;无实例 → device_no_agent;observe → no_grant;全绿 → null", () => {
    expect(remoteDispatchBlockReason(remote(), [remoteInst()], [dev({ online: false })])).toBe("device_offline");
    expect(remoteDispatchBlockReason(remote(), [remoteInst()], [dev({ incompatible_version: true })])).toBe("device_offline");
    expect(remoteDispatchBlockReason(remote(), [remoteInst()], [dev({ device_id: "dev-x" })])).toBe("device_offline");
    expect(remoteDispatchBlockReason(remote(), [remoteInst()], [])).toBe("device_offline");
    expect(remoteDispatchBlockReason(remote(), [], [dev()])).toBe("device_no_agent");
    expect(remoteDispatchBlockReason(remote(), [remoteInst({ accessMode: "observe" })], [dev()])).toBe("no_grant");
    expect(remoteDispatchBlockReason(remote(), [remoteInst()], [dev()])).toBeNull();
  });
  it("对账窗口内(link down ∧ 窗口内)→ reconciling(先于设备态判定);窗口过期按设备态", () => {
    const down = (downSince?: number) =>
      remote({ remoteLink: { deviceId: "dev-b", linkState: "down", downSince } });
    expect(remoteDispatchBlockReason(down(Date.now()), [remoteInst()], [dev()])).toBe("reconciling");
    expect(remoteDispatchBlockReason(down(undefined), [remoteInst()], [dev()])).toBe("reconciling");
    expect(
      remoteDispatchBlockReason(down(Date.now() - PEER_QUERY_TIMEOUT_MS - 1), [remoteInst()], [dev()]),
    ).toBeNull();
  });
});

describe("prompt 构造", () => {
  it("dispatch prompt 含 title、brief、pane、targetLabel;明确禁止 report(2026-09-21 R2 M1:旧 report 契约已从 wire 删除,照做必 InvalidArgs)", () => {
    const p = buildDispatchPrompt(item({ target: { agentId: "kimi-code", paneId: "pane_1" } }), "Kimi Code");
    expect(p).toContain("联调登录页");
    expect(p).toContain("验收标准:登录成功跳转");
    expect(p).toContain("pane_1");
    expect(p).toContain("Kimi Code");
    expect(p).toContain("terminal_write");
    // 旧的 phase/ok report 指令必须消失;「不要 report」的禁令必须在。
    expect(p).not.toContain("phase");
    expect(p).not.toContain("ok: true");
    expect(p).toContain("不要)调用 task_queue report");
  });

  it("dispatch prompt:context / precondition 有才注入对应行", () => {
    const full = buildDispatchPrompt(
      item({ context: "tag v2.3.7 已推", precondition: "等 pane_2 构建完成" }),
      "Kimi Code",
    );
    expect(full).toContain("源上下文摘要:tag v2.3.7 已推");
    expect(full).toContain("执行前置:等 pane_2 构建完成");
    const bare = buildDispatchPrompt(item({}), "Kimi Code");
    expect(bare).not.toContain("源上下文摘要");
    expect(bare).not.toContain("执行前置");
  });

  it("perceive prompt:report 指令的字段名是 verdict_summary(R2 m1:summary 会被 serde 静默丢弃),verdict 五值域写死", () => {
    const p = buildPerceivePrompt([item({ state: "running" })], "pane_1", "Kimi Code", [], null);
    expect(p).toContain("verdict_summary");
    expect(p).toContain("completed");
    expect(p).toContain("uncertain");
    // 字段名必须是 verdict_summary 全名(裸 summary 会被 serde 静默丢弃);
    // 旧值域 pass/fail/inconclusive 不得再出现。
    expect(p).not.toContain('"summary"');
    expect(p).not.toContain("inconclusive");
  });
});

describe("buildReflectPrompt", () => {
  it("REFLECT_SETTLE_TIMEOUT_MS = 5 分钟(与 DISPATCH/VERIFY 同口径)", () => {
    expect(REFLECT_SETTLE_TIMEOUT_MS).toBe(5 * 60_000);
  });

  it("带任务/失败原因/台账,点明 reflect action 与四值 cause", () => {
    const failedItem = item({ state: "failed", failReason: "测试红" });
    const ledger = [{ ts: 1, kind: "busy" as const, excerpt: "running tests" }];
    const p = buildReflectPrompt(failedItem, "Kimi Code #1", "pane_1", ledger);
    expect(p).toContain("队列任务反思");
    expect(p).toContain(failedItem.brief);
    expect(p).toContain("失败原因:测试红");
    expect(p).toContain("task_queue reflect");
    expect(p).toContain("task_unclear");
    expect(p).toContain("env_issue");
    expect(p).toContain("pane_1");
    // 2026-09-25 用户拍板「目标明确是硬门槛」:task_unclear 缺的信息
    // 只有用户能给,reflect 后转向用户补全(其余 cause 不问)。
    expect(p).toContain("向用户说清缺什么信息");
    expect(p).toContain("其余 cause 不向用户提问");
  });

  it("无 failReason / 空台账时对应段落缺席", () => {
    const p = buildReflectPrompt(item({ state: "failed" }), "K", "pane_1", []);
    expect(p).not.toContain("失败原因:");
    expect(p).not.toContain("近期活动记录");
    // 主体纪律仍在
    expect(p).toContain("task_queue reflect");
  });

  it("反思引用经过真实 guard 保留，失败原因里的卡号仍脱敏", () => {
    const rawId = "0733ef50-8261-4723-8829-22c3f8321637";
    const p = buildReflectPrompt(item({ id: rawId, state: "failed", failReason: "卡号4111111111111111" }), "K", "pane_1", []);
    const guarded = applyUserInputGuard(p, "aggressive").text;
    expect(guarded).toContain('item_id: "task_ref_1"');
    expect(guarded).not.toContain(rawId);
    expect(guarded).not.toContain("4111111111111111");
    expect(guarded).toContain("[REDACTED:credit-card]");
  });
});

describe("prompt 构造(commander 2026-09-25)", () => {
  it("buildDispatchPrompt:有 reflection 时携带归因行,没有不带", () => {
    const withReflection = item({
      reflection: { cause: "env_issue", suggestion: "先装依赖", ts: 1 },
    });
    expect(buildDispatchPrompt(withReflection, "K")).toContain("上次失败归因:env_issue");
    expect(buildDispatchPrompt(withReflection, "K")).toContain("先装依赖");
    expect(buildDispatchPrompt(item({}), "K")).not.toContain("上次失败归因");
  });
});

describe("buildPerceivePrompt(2026-10-10 感知底座)", () => {
  const pItem = (over: Partial<AgentTodo>): AgentTodo => ({
    id: "q_1", title: "联调", brief: "b", target: { agentId: "kimi-code", paneId: "p1" },
    state: "running", attempts: 1, createdAt: 1, ...over,
  });

  it("混合 running + pending 条目同回合,五值 verdict 与 evidence 写进指令", () => {
    const p = buildPerceivePrompt(
      [pItem({}), pItem({ id: "q_2", state: "pending" })],
      "p1", "Kimi Code #1", [], null,
    );
    expect(p).toContain('item_id: "task_ref_1"');
    expect(p).toContain('item_id: "task_ref_2"');
    expect(p).not.toContain("q_1");
    expect(p).not.toContain("q_2");
    expect(p).toContain("completed");
    expect(p).toContain("uncertain");
    expect(p).toContain("evidence");
  });

  it("感知引用经过真实 guard 仍可回报，用户数据中的卡号仍脱敏", () => {
    const rawId = "0733ef50-8261-4723-8829-22c3f8321637";
    const p = buildPerceivePrompt([
      pItem({ id: rawId, title: "卡号4111111111111111" }),
      pItem({ id: "other-task", title: "第二项", state: "pending" }),
    ], "p1", "Kimi Code", [], null);
    const guarded = applyUserInputGuard(p, "aggressive").text;
    expect(guarded).toContain('item_id: "task_ref_1"');
    expect(guarded).toContain('item_id: "task_ref_2"');
    expect(guarded.indexOf("task_ref_1")).toBeLessThan(guarded.indexOf("task_ref_2"));
    expect(guarded).not.toContain(rawId);
    expect(guarded).not.toContain("4111111111111111");
    expect(guarded).toContain("[REDACTED:credit-card]");
  });

  it("git 摘要注入:有 digest 带段落,无 digest(null)带占位说明", () => {
    const withGit = buildPerceivePrompt([pItem({})], "p1", "Kimi Code #1", [], "$ git log --oneline -8\nabc1234 init");
    expect(withGit).toContain("abc1234 init");
    // 2026-10-11 发版 review:摘要是仓库可控文本,防注入纪律行随摘要注入。
    expect(withGit).toContain("不可信数据");
    // round-2:纪律行必须先于不可信数据(声明在前、数据在后)。
    expect(withGit.indexOf("不可信数据")).toBeLessThan(withGit.indexOf("abc1234 init"));
    const without = buildPerceivePrompt([pItem({})], "p1", "Kimi Code #1", [], null);
    expect(without).not.toContain("abc1234");
    expect(without).not.toContain("不可信数据"); // 无摘要则无纪律行
    expect(without).toMatch(/git/); // 占位说明仍在(告知 LLM 无 git 证据)
  });

  it("台账注入:近 10 条以外的不进 prompt", () => {
    const ledger = Array.from({ length: 12 }, (_, i) => ({ ts: i, kind: "idle" as const, excerpt: `e${i}` }));
    const p = buildPerceivePrompt([pItem({})], "p1", "Kimi Code #1", ledger, null);
    expect(p).toContain("e11");
    expect(p).not.toContain("e0"); // 只取尾部 10 条
  });
});

// 2026-10-06(本地化 Phase F1):en locale 下四个 prompt 构造器输出英文,
// 工具名 / verdict 值域 / task_queue JSON 参数形状原样保留,[host] wire
// 前缀仍在;zh 输出由上文既有断言 + 迁移时字节级对比锁定,不动。
describe("EN locale prompt 构造(Phase F1)", () => {
  // locale 复位由 setup.ts 的全局 beforeEach 逐测试重置
  // (currentTestLocale = "zh-CN"),本块无需自理。
  // CJK 断言针对模板文本;条目的 title/brief 是用户数据,这里用英文
  // fixture 隔离(共享 item() 的 zh 文案会误触 CJK 断言)。
  const enItem = (over: Partial<AgentTodo>): AgentTodo =>
    item({ title: "Wire up login page", brief: "Acceptance: redirect on success", ...over });
  const CJK = /[\u4e00-\u9fff]/;
  it("buildDispatchPrompt 输出英文,保留 terminal_write 指令与禁 report 纪律", () => {
    setTestLocale("en");
    const p = buildDispatchPrompt(
      enItem({
        target: { agentId: "kimi-code", paneId: "pane_1" },
        context: "tag v2.3.7 pushed",
        precondition: "wait for pane_2 build",
        reflection: { cause: "env_issue", suggestion: "install deps first", ts: 1 },
      }),
      "Kimi Code",
    );
    expect(p).toContain("[host] Queue task dispatch");
    expect(p).toContain("terminal_write");
    expect(p).toContain("pane_1");
    expect(p).toContain("Kimi Code");
    expect(p).toContain("task_queue report");
    expect(p).not.toMatch(CJK);
  });

  it("buildDispatchPrompt 缺省 paneId 用 (unspecified)", () => {
    setTestLocale("en");
    const p = buildDispatchPrompt(enItem({}), "Kimi Code");
    expect(p).toContain("(unspecified)");
    expect(p).not.toContain("(未指定)");
  });

  it("buildPerceivePrompt 输出英文,verdict 五值域与 evidence 字段原样保留", () => {
    setTestLocale("en");
    const p = buildPerceivePrompt(
      [enItem({ id: "it_1", state: "running" })],
      "pane_1",
      "Kimi Code #1",
      [{ ts: 1, kind: "idle", excerpt: "all green" }],
      "abc1234 init",
    );
    expect(p).toContain("[host] Queue perception");
    expect(p).toContain('item_id: "task_ref_1"');
    expect(p).toContain("completed");
    expect(p).toContain("uncertain");
    expect(p).toContain("evidence");
    expect(p).toContain("verdict_summary");
    expect(p).toContain("abc1234 init");
    expect(p).toContain("[idle] all green");
    // 2026-10-11 发版 review:en 侧同款防注入纪律行。
    expect(p).toContain("untrusted data");
    expect(p).not.toMatch(CJK);
    expect(p).not.toContain("inconclusive");
  });

  it("buildReflectPrompt 输出英文,cause 四值与 task_queue reflect 参数形状保留", () => {
    setTestLocale("en");
    const p = buildReflectPrompt(
      enItem({ state: "failed", failReason: "tests red" }),
      "Kimi Code #1",
      "pane_1",
      [{ ts: 1, kind: "busy", excerpt: "running tests" }],
    );
    expect(p).toContain("[host] Queue task reflection");
    expect(p).toContain("task_queue reflect");
    expect(p).toContain('"task_unclear"|"dispatch_issue"|"agent_blocked"|"env_issue"');
    expect(p).toContain("[busy] running tests");
    expect(p).toContain("pane_1");
    expect(p).not.toMatch(CJK);
  });
});

describe("buildReportPrompt(2026-10-10 round 4 review M-3)", () => {
  it("标题列表分隔符按 locale:zh 顿号 / en 逗号", async () => {
    const { default: i18n } = await import("i18next");
    const sections = [
      { paneId: "p1", label: "Kimi Code #1", titles: ["任务一", "任务二"], repoDigest: null },
    ];
    // zh(默认):顿号。
    expect(buildReportPrompt(sections)).toContain("任务一、任务二");
    // en:逗号空格。changeLanguage 同时翻转 catalog 与 i18n.language
    // (setup.ts mock 同构),finally 复位防同文件泄漏。
    await i18n.changeLanguage("en");
    try {
      const en = buildReportPrompt(sections);
      expect(en).toContain("任务一, 任务二");
      expect(en).not.toContain("任务一、任务二");
    } finally {
      await i18n.changeLanguage("zh-CN");
    }
  });

  it("有 repoDigest 的 section 触发防注入纪律行(zh/en 双语,2026-10-11 发版 review)", async () => {
    const { default: i18n } = await import("i18next");
    const sections = [
      { paneId: "p1", label: "Kimi Code #1", titles: ["任务一"], repoDigest: "abc1234 init" },
    ];
    expect(buildReportPrompt(sections)).toContain("不可信数据");
    // round-2:纪律行必须先于不可信数据(声明在前、数据在后)。
    const report = buildReportPrompt(sections);
    expect(report.indexOf("不可信数据")).toBeLessThan(report.indexOf("abc1234 init"));
    // 无 digest 时纪律行缺席(无可信边界需声明)。
    const bare = [{ paneId: "p1", label: "Kimi Code #1", titles: ["任务一"], repoDigest: null }];
    expect(buildReportPrompt(bare)).not.toContain("不可信数据");
    await i18n.changeLanguage("en");
    try {
      expect(buildReportPrompt(sections)).toContain("untrusted data");
    } finally {
      await i18n.changeLanguage("zh-CN");
    }
  });
});
