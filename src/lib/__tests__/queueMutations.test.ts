// src/lib/__tests__/queueMutations.test.ts
// 2026-09-21 跨 Agent ToDoList 重设计(Task 6):queue_mutation_requested
// 新口径 —— action = create / dispatch / report(2026-09-25 commander
// Task 5 增 reflect)。create 落 addAgentTodo
// (target_pane_id 存在性校验保留,不再有 dispatch_mode);dispatch 预检
// (条目存在 + pending + peekDispatchBlockReason)后
// void dispatchAgentTodoNow,被闸 toast queue.blocked.* + warn(no_grant
// 例外:放行给引擎走顺带授权,2026-09-23 发版 review m-2),条目不存在
// /非 pending 静默忽略;report 一律经引擎 notifyPerceiveVerdict(不自行写
// state;2026-10-10 感知底座:verdict 五值 completed|in_progress|failed|
// uncertain|unrelated,受理闸按条目状态路由,evidence ≤500 字符超限整条
// fail-closed),放宽为 string 的 verdict/state 对未知值(含旧六值
// pass/fail/inconclusive/done/doing)fail-closed;
// reflect(2026-09-25 spec §6.3):failed 条目 + 白名单 cause + 非空
// suggestion 才落 reflection 并通知引擎 notifyReflection(自动重试判定
// 在引擎,受理闸只认本条目 reflect 回合在途的结论)。
import { beforeEach, describe, expect, it, vi } from "vitest";
import { useStore } from "../store";
import { handleQueueMutation, resolveQueuePane } from "../queueMutations";
import { getCurrentTurnConversationId } from "../llmEventListener";
import {
  __resetRunningAgentsForTests,
  applyInteractionEvent,
  remotePaneId,
} from "../runningAgents";
import { __resetPeerSyncForTests, __seedPeerDeviceForTest } from "../peerSync";
import { toastWarningMock, invokeMock } from "../../test/setup";
import type { QueueMutationEvt } from "../llmTypes";

vi.mock("../handoffDispatch", () => ({
  dispatchAgentTodoNow: vi.fn(async () => {}),
  notifyPerceiveVerdict: vi.fn(),
  notifyReflection: vi.fn(),
  peekDispatchBlockReason: vi.fn(() => null),
  maybeAdoptAgentTodo: vi.fn(() => false),
  __resetHandoffDispatchForTests: vi.fn(),
}));
vi.mock("../llmEventListener", () => ({
  getCurrentTurnConversationId: vi.fn(() => "conv_1"),
}));

import {
  dispatchAgentTodoNow,
  notifyPerceiveVerdict,
  notifyReflection,
  peekDispatchBlockReason,
  maybeAdoptAgentTodo,
} from "../handoffDispatch";

const dispatchMock = vi.mocked(dispatchAgentTodoNow);
const perceiveVerdictMock = vi.mocked(notifyPerceiveVerdict);
const reflectMock = vi.mocked(notifyReflection);
const peekMock = vi.mocked(peekDispatchBlockReason);
const adoptMock = vi.mocked(maybeAdoptAgentTodo);

const CONV = "conv_1";

// mutation_id 去重落地后,跨用例复用同一 id 会被当重放丢弃 —— 每个用例取唯一 id。
let mutSeq = 0;
function evt(partial: Partial<QueueMutationEvt>): QueueMutationEvt {
  return {
    kind: "queue_mutation_requested",
    mutation_id: `qm_${++mutSeq}`,
    conversation_id: CONV,
    action: "create",
    ...partial,
  } as QueueMutationEvt;
}

// seedPane 必须按 TerminalTab 真实 shape 落(tab 是 pane 容器,
// findPaneById 查 tab.panes[paneId])。支持一次播多个(每 pane 一个 tab)。
function seedPane(...paneIds: string[]) {
  useStore.setState({
    terminal: {
      ...useStore.getState().terminal,
      tabs: paneIds.map((paneId) => ({
        id: `tab_${paneId}`,
        layout: { kind: "leaf" as const, paneId },
        panes: {
          [paneId]: { id: paneId, sessionId: "", title: "kimi", cwd: "~/.kaya", hasForeground: true, status: "alive" as const, createdAt: 1 },
        },
        activePaneId: paneId,
        createdAt: 1,
      })),
      activeTabId: `tab_${paneIds[0]}`,
    },
  });
}

async function seedPending(): Promise<string> {
  return (await useStore.getState().addAgentTodo({
    title: "联调",
    brief: "b",
    target: { agentId: "kimi-code", paneId: "pane_1" },
  }))!;
}

beforeEach(() => {
  vi.mocked(getCurrentTurnConversationId).mockReturnValue(CONV);
  __resetRunningAgentsForTests();
  __resetPeerSyncForTests();
  dispatchMock.mockClear();
  perceiveVerdictMock.mockClear();
  reflectMock.mockClear();
  peekMock.mockClear();
  peekMock.mockReturnValue(null);
  adoptMock.mockClear();
  toastWarningMock.mockClear();
  useStore.setState({
    todoList: [],
    agentTarget: null,
    terminal: { tabs: [], activeTabId: "" },
    commanderConfirmMode: "ask",
  });
});

describe("handleQueueMutation(create)", () => {
  it("必填三字段 + 可选参数全部映射进 addAgentTodo", async () => {
    seedPane("p1", "p_watch");
    await handleQueueMutation(evt({
      action: "create",
      title: "发布官网",
      brief: "含验收标准",
      target_agent_id: "kimi-code",
      target_pane_id: "p1",
      source_pane_id: "p_src",
      context: "ctx",
      precondition: "发版完成",
      watch_pane_id: "p_watch",
    }));
    const [item] = useStore.getState().todoList;
    expect(item).toMatchObject({
      title: "发布官网",
      brief: "含验收标准",
      state: "pending",
      target: { agentId: "kimi-code", paneId: "p1" },
      sourcePaneId: "p_src",
      context: "ctx",
      precondition: "发版完成",
      watchPaneId: "p_watch",
    });
  });

  it("缺 title / brief / target_agent_id 任一即拒", async () => {
    await handleQueueMutation(evt({ action: "create", brief: "b", target_agent_id: "kimi-code" }));
    await handleQueueMutation(evt({ action: "create", title: "t", target_agent_id: "kimi-code" }));
    await handleQueueMutation(evt({ action: "create", title: "t", brief: "b" }));
    expect(useStore.getState().todoList).toHaveLength(0);
  });

  // 接管(2026-09-26 spec §4.1):create 落库后同步尝试 adopt —— 目标此刻
  // 在忙则立即 running(零延迟覆盖「先 terminal_write 发活、后补建条目」);
  // 忙闲判定与兜底解析都在引擎 maybeAdoptAgentTodo,这里只测接线。
  it("create 落库后对条目调一次 maybeAdoptAgentTodo 尝试接管", async () => {
    seedPane("p1");
    await handleQueueMutation(evt({
      action: "create", title: "验收端点", brief: "b",
      target_agent_id: "kimi-code", target_pane_id: "p1",
    }));
    expect(adoptMock).toHaveBeenCalledTimes(1);
    expect(adoptMock.mock.calls[0]![0]).toMatchObject({
      title: "验收端点", state: "pending",
      target: { agentId: "kimi-code", paneId: "p1" },
    });
  });

  it("create 校验失败(缺字段 / 幽灵 pane)不触发接管尝试", async () => {
    await handleQueueMutation(evt({ action: "create", brief: "b", target_agent_id: "kimi-code" }));
    await handleQueueMutation(evt({
      action: "create", title: "t", brief: "b", target_agent_id: "kimi-code",
      target_pane_id: "pane_not_exist",
    }));
    expect(adoptMock).not.toHaveBeenCalled();
  });

  it("target_pane_id 不存在 → 拒(幽灵条目不再产生);pane 存在则落", async () => {
    await handleQueueMutation(evt({
      action: "create", title: "t", brief: "b", target_agent_id: "kimi-code",
      target_pane_id: "pane_not_exist",
    }));
    expect(useStore.getState().todoList).toHaveLength(0);
    seedPane("p1");
    await handleQueueMutation(evt({
      action: "create", title: "t", brief: "b", target_agent_id: "kimi-code",
      target_pane_id: "p1",
    }));
    expect(useStore.getState().todoList).toHaveLength(1);
  });

  it("watch_pane_id 不存在 → 拒(2026-09-21 review F3:拼错的信号 pane 永久无信号且零提示)", async () => {
    seedPane("p1");
    await handleQueueMutation(evt({
      action: "create", title: "t", brief: "b", target_agent_id: "kimi-code",
      target_pane_id: "p1", watch_pane_id: "pane_not_exist",
    }));
    expect(useStore.getState().todoList).toHaveLength(0);
    // watch pane 存在则落。
    seedPane("p1", "p_watch");
    await handleQueueMutation(evt({
      action: "create", title: "t", brief: "b", target_agent_id: "kimi-code",
      target_pane_id: "p1", watch_pane_id: "p_watch",
    }));
    expect(useStore.getState().todoList).toHaveLength(1);
    expect(useStore.getState().todoList[0]!.watchPaneId).toBe("p_watch");
  });

  it("source_pane_id 缺省回退当前绑定 pane", async () => {
    useStore.setState({
      agentTarget: { tabId: "pane_1", agentId: "kimi-code", displayName: "Kimi Code", label: "Kimi Code #1" },
    });
    await handleQueueMutation(evt({ action: "create", title: "t", brief: "b", target_agent_id: "kimi-code" }));
    expect(useStore.getState().todoList[0]!.sourcePaneId).toBe("pane_1");
  });

  it("wire 的 source_pane_id 优先于当前绑定", async () => {
    useStore.setState({
      agentTarget: { tabId: "pane_1", agentId: "kimi-code", displayName: "Kimi Code", label: "Kimi Code #1" },
    });
    await handleQueueMutation(evt({
      action: "create", title: "t", brief: "b", target_agent_id: "kimi-code",
      source_pane_id: "pane_9",
    }));
    expect(useStore.getState().todoList[0]!.sourcePaneId).toBe("pane_9");
  });
});

describe("legacy authority cutover", () => {
  it("LLM create/dispatch/report/reflect 在 migrating 下均不写旧任务", async () => {
    const pending = await seedPending();
    const running = await seedPending();
    await useStore.getState().transitionAgentTodo(running, "running");
    const failed = await seedPending();
    await useStore.getState().transitionAgentTodo(failed, "failed", "测试红");
    invokeMock.mockImplementation(async (cmd) => cmd === "coordination_scheduling_authority"
      ? { authority: "migrating", writer_epoch: 5, tombstone: true }
      : undefined);
    const before = useStore.getState().todoList;
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      await handleQueueMutation(evt({
        action: "create", title: "新任务", brief: "b", target_agent_id: "kimi-code",
      }));
      await handleQueueMutation(evt({ action: "dispatch", item_id: pending }));
      await handleQueueMutation(evt({ action: "report", item_id: running, verdict: "completed" }));
      await handleQueueMutation(evt({
        action: "reflect", item_id: failed, cause: "agent_blocked", suggestion: "补充上下文",
      }));
      expect(useStore.getState().todoList).toEqual(before);
    } finally {
      warn.mockRestore();
    }
  });
});

describe("handleQueueMutation(dispatch)", () => {
  it("pending + 闸全过 → void dispatchAgentTodoNow(item_id)", async () => {
    const id = await seedPending();
    await handleQueueMutation(evt({ action: "dispatch", item_id: id }));
    expect(peekMock).toHaveBeenCalledWith(id);
    expect(dispatchMock).toHaveBeenCalledTimes(1);
    expect(dispatchMock).toHaveBeenCalledWith(id);
  });

  it("条目不存在 → 静默忽略 + warn,不查闸不调引擎", async () => {
    await handleQueueMutation(evt({ action: "dispatch", item_id: "nope" }));
    expect(peekMock).not.toHaveBeenCalled();
    expect(dispatchMock).not.toHaveBeenCalled();
    expect(toastWarningMock).not.toHaveBeenCalled();
  });

  it("非 pending(running)→ 静默忽略 + warn,不 toast 不调引擎", async () => {
    const id = await seedPending();
    await useStore.getState().markAgentTodoRunning(id, "pane_1");
    await handleQueueMutation(evt({ action: "dispatch", item_id: id }));
    expect(peekMock).not.toHaveBeenCalled();
    expect(dispatchMock).not.toHaveBeenCalled();
    expect(toastWarningMock).not.toHaveBeenCalled();
  });

  it("被闸 → toast queue.blocked.* + warn,不调引擎", async () => {
    peekMock.mockReturnValue("coding_off");
    const id = await seedPending();
    await handleQueueMutation(evt({ action: "dispatch", item_id: id }));
    expect(toastWarningMock).toHaveBeenCalledWith("Coding 模式未开启,无法派发");
    expect(dispatchMock).not.toHaveBeenCalled();
    expect(useStore.getState().todoList[0]!.state).toBe("pending");
  });

  it("no_grant 不拦:放行给引擎走顺带授权,与 UI 派发同口径(2026-09-23 发版 review m-2)", async () => {
    peekMock.mockReturnValue("no_grant");
    const id = await seedPending();
    await handleQueueMutation(evt({ action: "dispatch", item_id: id }));
    expect(dispatchMock).toHaveBeenCalledTimes(1);
    expect(dispatchMock).toHaveBeenCalledWith(id);
    expect(toastWarningMock).not.toHaveBeenCalled();
  });
});

describe("handleQueueMutation(report)", () => {
  it("五值 verdict 一律路由 notifyPerceiveVerdict,evidence 透传(2026-10-10 感知底座)", async () => {
    for (const v of ["completed", "in_progress", "failed", "uncertain", "unrelated"] as const) {
      const itemId = await seedPending();
      await handleQueueMutation(evt({
        action: "report", item_id: itemId, verdict: v,
        verdict_summary: "s", evidence: "git log 新增 2 个 commit",
      }));
      expect(perceiveVerdictMock).toHaveBeenLastCalledWith(itemId, v, "s", "git log 新增 2 个 commit");
    }
  });

  it("旧六值(pass/fail/inconclusive/done/doing)fail-closed 忽略", async () => {
    const itemId = await seedPending();
    for (const v of ["pass", "fail", "inconclusive", "done", "doing"]) {
      await handleQueueMutation(evt({ action: "report", item_id: itemId, verdict: v }));
    }
    expect(perceiveVerdictMock).not.toHaveBeenCalled();
  });

  it("evidence 超 500 字符整条忽略(fail-closed)", async () => {
    const itemId = await seedPending();
    await handleQueueMutation(evt({
      action: "report", item_id: itemId, verdict: "completed",
      evidence: "x".repeat(501),
    }));
    expect(perceiveVerdictMock).not.toHaveBeenCalled();
  });

  it("evidence 恰 500 字符放行(边界)", async () => {
    const itemId = await seedPending();
    await handleQueueMutation(evt({
      action: "report", item_id: itemId, verdict: "completed",
      verdict_summary: "s", evidence: "x".repeat(500),
    }));
    expect(perceiveVerdictMock).toHaveBeenCalledWith(itemId, "completed", "s", "x".repeat(500));
  });

  it("未知 verdict → fail-closed(忽略 + console.warn),不调引擎", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const id = await seedPending();
    await useStore.getState().markAgentTodoRunning(id, "pane_1");
    await handleQueueMutation(evt({ action: "report", item_id: id, verdict: "maybe" }));
    expect(perceiveVerdictMock).not.toHaveBeenCalled();
    expect(warn).toHaveBeenCalled();
    expect(useStore.getState().todoList[0]!.state).toBe("running");
    warn.mockRestore();
  });

  it("缺 verdict → 同样 fail-closed", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const id = await seedPending();
    await useStore.getState().markAgentTodoRunning(id, "pane_1");
    await handleQueueMutation(evt({ action: "report", item_id: id }));
    expect(perceiveVerdictMock).not.toHaveBeenCalled();
    expect(warn).toHaveBeenCalled();
    warn.mockRestore();
  });

  it("未知 state → fail-closed,即使 verdict 合法也不调引擎", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const id = await seedPending();
    await useStore.getState().markAgentTodoRunning(id, "pane_1");
    await handleQueueMutation(evt({ action: "report", item_id: id, verdict: "completed", state: "weird" }));
    expect(perceiveVerdictMock).not.toHaveBeenCalled();
    expect(warn).toHaveBeenCalled();
    warn.mockRestore();
  });

  it("合法 state(pending/running/failed)不影响 verdict 转发", async () => {
    const id = await seedPending();
    await useStore.getState().markAgentTodoRunning(id, "pane_1");
    await handleQueueMutation(evt({ action: "report", item_id: id, verdict: "completed", state: "running" }));
    expect(perceiveVerdictMock).toHaveBeenCalledWith(id, "completed", undefined, undefined);
  });

  it("条目不存在 → 忽略 + warn,不调引擎", async () => {
    await handleQueueMutation(evt({ action: "report", item_id: "nope", verdict: "completed" }));
    expect(perceiveVerdictMock).not.toHaveBeenCalled();
  });
});

describe("handleQueueMutation(reflect,2026-09-25 commander spec §6.3,Task 5)", () => {
  // 种子 failed 条目(只有 failed 可归因,引擎的 reflect 回合覆盖它)。
  async function seedFailed(): Promise<string> {
    const id = await seedPending();
    await useStore.getState().transitionAgentTodo(id, "failed", "验收未通过");
    return id;
  }

  it("failed 条目 + 合法 cause/suggestion → reflection 落库 + notifyReflection 通知引擎", async () => {
    const id = await seedFailed();
    await handleQueueMutation(evt({
      action: "reflect", item_id: id, cause: "agent_blocked", suggestion: "  补充上下文再派  ",
    }));
    const item = useStore.getState().todoList[0]!;
    expect(item.reflection?.cause).toBe("agent_blocked");
    expect(item.reflection?.suggestion).toBe("补充上下文再派"); // trim 后落库
    expect(item.reflection?.ts).toBeGreaterThan(0);
    expect(reflectMock).toHaveBeenCalledTimes(1);
    expect(reflectMock).toHaveBeenCalledWith(id, "agent_blocked");
  });

  it("端到端口径(评审 ⚠️):reflect 回合在途 + auto 模式的「落库 → 通知引擎 → retry 回 pending → 延迟派发」链路 —— 本文件锁前两环,引擎侧接续见 handoffDispatch.test.ts「auto 模式:reflect 落账(agent_blocked)→ 自动重试一次」", async () => {
    // handoffDispatch 在本文件整体 mock,引擎行为(retry / 登记延迟派发)
    // 无法在此驱动;该断言已在引擎侧用例覆盖,这里只断言本模块职责:
    // 落库 + 以正确参数调引擎钩子。
    useStore.setState({ commanderConfirmMode: "auto" });
    const id = await seedFailed();
    await handleQueueMutation(evt({
      action: "reflect", item_id: id, cause: "agent_blocked", suggestion: "补充上下文再派",
    }));
    expect(useStore.getState().todoList[0]!.reflection)
      .toMatchObject({ cause: "agent_blocked", suggestion: "补充上下文再派" });
    expect(reflectMock).toHaveBeenCalledWith(id, "agent_blocked");
  });

  it("非 failed 条目(pending)→ 忽略(reflect_not_failed),store 不变,不调引擎", async () => {
    const id = await seedPending();
    await handleQueueMutation(evt({
      action: "reflect", item_id: id, cause: "agent_blocked", suggestion: "s",
    }));
    expect(useStore.getState().todoList[0]!.reflection).toBeUndefined();
    expect(useStore.getState().todoList[0]!.state).toBe("pending");
    expect(reflectMock).not.toHaveBeenCalled();
  });

  it("未知 cause / 空或缺省 suggestion / 缺省 cause → 忽略(reflect_invalid_args),store 不变", async () => {
    const id = await seedFailed();
    await handleQueueMutation(evt({ action: "reflect", item_id: id, cause: "weird_cause", suggestion: "s" }));
    await handleQueueMutation(evt({ action: "reflect", item_id: id, cause: "agent_blocked", suggestion: "   " }));
    await handleQueueMutation(evt({ action: "reflect", item_id: id, suggestion: "s" }));
    await handleQueueMutation(evt({ action: "reflect", item_id: id, cause: "agent_blocked" }));
    expect(useStore.getState().todoList[0]!.reflection).toBeUndefined();
    expect(reflectMock).not.toHaveBeenCalled();
  });

  it("条目不存在 → 忽略(reflect_unknown_item),不调引擎", async () => {
    await handleQueueMutation(evt({
      action: "reflect", item_id: "nope", cause: "agent_blocked", suggestion: "s",
    }));
    expect(reflectMock).not.toHaveBeenCalled();
  });

  it("mutation_id 去重 + 外部会话豁免与 create 同口径", async () => {
    const id = await seedFailed();
    const e = evt({ action: "reflect", item_id: id, cause: "agent_blocked", suggestion: "s" });
    await handleQueueMutation(e);
    await handleQueueMutation(e); // 同一 mutation_id 重放:只落一次
    expect(reflectMock).toHaveBeenCalledTimes(1);
    // 外部会话(IM/remote)的同名事件:忽略。
    const id2 = await seedFailed();
    await handleQueueMutation({
      ...evt({ action: "reflect", item_id: id2, cause: "env_issue", suggestion: "s" }),
      conversation_id: "conv_im",
    });
    expect(reflectMock).toHaveBeenCalledTimes(1);
    expect(useStore.getState().todoList[1]!.reflection).toBeUndefined();
  });
});

describe("handleQueueMutation(通用闸门)", () => {
  it("非当前桌面会话(IM/remote)的事件被忽略", async () => {
    await handleQueueMutation({
      kind: "queue_mutation_requested",
      mutation_id: `qm_${++mutSeq}`,
      conversation_id: "conv_im",
      action: "create",
      title: "x",
      brief: "b",
      target_agent_id: "kimi-code",
    });
    expect(useStore.getState().todoList).toHaveLength(0);
  });

  it("mutation_id 去重:同一 id 重放只落一次", async () => {
    const e = evt({ action: "create", title: "t", brief: "b", target_agent_id: "kimi-code" });
    await handleQueueMutation(e);
    await handleQueueMutation(e);
    expect(useStore.getState().todoList).toHaveLength(1);
  });
});

function seedRemote(opts: {
  deviceId: string;
  deviceName?: string;
  paneId: string;
  agentId?: string;
  accessMode?: "observe" | "control" | "off";
  generation?: string;
  online?: boolean;
  incompatible?: boolean;
}) {
  __seedPeerDeviceForTest({
    device_id: opts.deviceId,
    device_name: opts.deviceName ?? opts.deviceId,
    online: opts.online ?? true,
    protocol_v: opts.incompatible ? 1 : 2,
    incompatible_version: opts.incompatible ?? false,
    last_seen_ms: 1,
  });
  applyInteractionEvent(
    {
      kind: "idle",
      tab_id: remotePaneId(opts.deviceId, opts.paneId),
      agent_id: opts.agentId ?? "kimi-code",
      excerpt: "",
      options: [],
    },
    { deviceId: opts.deviceId, deviceName: opts.deviceName ?? opts.deviceId },
    {
      accessMode: opts.accessMode ?? "control",
      ...(opts.generation !== undefined ? { generation: opts.generation } : { generation: "1:1" }),
    },
  );
}

describe("resolveQueuePane & handleQueueMutation(create) 跨机/本机解析与防碰撞", () => {
  it("原生唯一远程 target_pane_id → 规范化为 remote:<dev>:<pane> 且回填 deviceId", async () => {
    seedRemote({ deviceId: "dev-b", paneId: "p_remote" });
    await handleQueueMutation(evt({
      action: "create",
      title: "远程任务",
      brief: "跑测",
      target_agent_id: "kimi-code",
      target_pane_id: "p_remote",
    }));
    const [item] = useStore.getState().todoList;
    expect(item?.target).toEqual({
      agentId: "kimi-code",
      paneId: "remote:dev-b:p_remote",
      deviceId: "dev-b",
    });
  });

  it("canonical remote:<dev>:<pane> 仅命中在线兼容已授权实例才放行", async () => {
    expect(resolveQueuePane("remote:dev-x:p9", undefined, { tabs: [] })).toEqual({
      ok: false,
      reason: "create_unknown_pane",
    });
    expect(resolveQueuePane("remote:dev-x:", undefined, { tabs: [] })).toEqual({
      ok: false,
      reason: "create_unknown_pane",
    });

    seedRemote({ deviceId: "dev-b", paneId: "p1", agentId: "kimi-code" });
    expect(resolveQueuePane("remote:dev-b:p1", "dev-c", { tabs: [] })).toEqual({
      ok: false,
      reason: "create_device_mismatch",
    });
    expect(resolveQueuePane("remote:dev-b:p1", "local", { tabs: [] })).toEqual({
      ok: false,
      reason: "create_device_mismatch",
    });
    expect(resolveQueuePane("remote:dev-b:p1", "dev-b", { tabs: [], requiredAgentId: "claude-code" })).toEqual({
      ok: false,
      reason: "create_agent_mismatch",
    });
    expect(resolveQueuePane("remote:dev-b:p1", undefined, { tabs: [], requiredAgentId: "kimi-code" })).toEqual({
      ok: true,
      kind: "remote",
      paneId: "remote:dev-b:p1",
      deviceId: "dev-b",
    });
  });

  it("未授权（accessMode=off）/ 缺 generation / 离线 / 版本不兼容的远端实例均 fail-closed", async () => {
    seedRemote({ deviceId: "dev-off", paneId: "p_off", accessMode: "off" });
    seedRemote({ deviceId: "dev-offline", paneId: "p_down", online: false });
    seedRemote({ deviceId: "dev-old", paneId: "p_old", incompatible: true });
    __seedPeerDeviceForTest({
      device_id: "dev-nogen",
      device_name: "NoGen",
      online: true,
      protocol_v: 2,
      incompatible_version: false,
      last_seen_ms: 1,
    });
    applyInteractionEvent(
      { kind: "idle", tab_id: remotePaneId("dev-nogen", "p_nogen"), agent_id: "kimi-code", excerpt: "", options: [] },
      { deviceId: "dev-nogen", deviceName: "NoGen" },
      { accessMode: "control" },
    );

    for (const [pane, dev] of [
      ["p_off", undefined],
      ["remote:dev-off:p_off", undefined],
      ["p_down", undefined],
      ["p_old", undefined],
      ["p_nogen", undefined],
      ["p_off", "dev-off"],
    ] as const) {
      expect(resolveQueuePane(pane, dev, { tabs: [] })).toEqual({
        ok: false,
        reason: "create_unknown_pane",
      });
    }
  });

  it("本机↔远程 / 多远程同原生 paneId 碰撞未传 device_id 一律 fail-closed；传 device_id 精确消歧", async () => {
    seedPane("shared");
    seedRemote({ deviceId: "dev-b", paneId: "shared", agentId: "kimi-code" });
    seedRemote({ deviceId: "dev-c", paneId: "shared", agentId: "claude-code" });
    const tabs = useStore.getState().terminal.tabs;

    expect(resolveQueuePane("shared", undefined, { tabs })).toEqual({
      ok: false,
      reason: "create_ambiguous_pane",
    });
    expect(resolveQueuePane("shared", "local", { tabs })).toEqual({
      ok: true,
      kind: "local",
      paneId: "shared",
    });
    expect(resolveQueuePane("shared", "dev-b", { tabs, requiredAgentId: "kimi-code" })).toEqual({
      ok: true,
      kind: "remote",
      paneId: "remote:dev-b:shared",
      deviceId: "dev-b",
    });
    expect(resolveQueuePane("shared", "dev-c", { tabs, requiredAgentId: "kimi-code" })).toEqual({
      ok: false,
      reason: "create_agent_mismatch",
    });
    // watch_pane_id 不带 requiredAgentId，observe 也可作观察窗
    seedRemote({ deviceId: "dev-obs", paneId: "w1", agentId: "claude-code", accessMode: "observe" });
    await handleQueueMutation(evt({
      action: "create",
      title: "跨机协作",
      brief: "等观察窗口空",
      target_agent_id: "kimi-code",
      target_pane_id: "shared",
      target_device_id: "dev-b",
      watch_pane_id: "w1",
      watch_device_id: "dev-obs",
    }));
    expect(useStore.getState().todoList).toHaveLength(1);
    expect(useStore.getState().todoList[0]).toMatchObject({
      target: { agentId: "kimi-code", paneId: "remote:dev-b:shared", deviceId: "dev-b" },
      watchPaneId: "remote:dev-obs:w1",
    });
  });

  it("远端设备名恰为 'local' 时，'local' 不劫持到本机", () => {
    seedPane("p1");
    seedRemote({ deviceId: "local", paneId: "p1", agentId: "kimi-code" });
    const tabs = useStore.getState().terminal.tabs;
    expect(resolveQueuePane("p1", "local", { tabs })).toEqual({
      ok: true,
      kind: "remote",
      paneId: "remote:local:p1",
      deviceId: "local",
    });
  });

  it("watch_device_id 无 watch_pane_id / 空字符串 / 缺 pane 时 target_device_id 校验", async () => {
    seedPane("p1");
    seedRemote({ deviceId: "dev-b", paneId: "p2", agentId: "kimi-code" });

    // watch_device_id without watch_pane_id
    await handleQueueMutation(evt({
      action: "create", title: "t", brief: "b", target_agent_id: "kimi-code",
      watch_device_id: "dev-b",
    }));
    // blank target_pane_id / blank target_device_id
    await handleQueueMutation(evt({
      action: "create", title: "t", brief: "b", target_agent_id: "kimi-code",
      target_pane_id: "   ",
    }));
    await handleQueueMutation(evt({
      action: "create", title: "t", brief: "b", target_agent_id: "kimi-code",
      target_device_id: "   ",
    }));
    // unknown device / mismatched agent on device without pane_id
    await handleQueueMutation(evt({
      action: "create", title: "t", brief: "b", target_agent_id: "kimi-code",
      target_device_id: "dev-missing",
    }));
    await handleQueueMutation(evt({
      action: "create", title: "t", brief: "b", target_agent_id: "claude-code",
      target_device_id: "dev-b",
    }));
    expect(useStore.getState().todoList).toHaveLength(0);

    // valid target_device_id without target_pane_id ("local" & online remote with matching agent)
    await handleQueueMutation(evt({
      action: "create", title: "本机无钉", brief: "b", target_agent_id: "kimi-code",
      target_device_id: "local",
    }));
    await handleQueueMutation(evt({
      action: "create", title: "远端无钉", brief: "b", target_agent_id: "kimi-code",
      target_device_id: "dev-b",
    }));
    expect(useStore.getState().todoList).toHaveLength(2);
    expect(useStore.getState().todoList[0]!.target).toEqual({ agentId: "kimi-code" });
    expect(useStore.getState().todoList[1]!.target).toEqual({ agentId: "kimi-code", deviceId: "dev-b" });
  });
});
