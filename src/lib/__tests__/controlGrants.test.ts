import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

// mock 方式说明:不能用 vi.mock("../tauri") 整模块替换 —— setup.ts 的
// hoisted import 链(llmEventListener → controlGrants → tauri)在
// setup 阶段就把真实 tauri 模块实例缓存进 module registry,测试文件里
// 后注册的 mock 拿不到 controlGrants 已绑定的那份。改用 vi.spyOn 替换
// 同一模块实例上的导出(vitest transform 下 ESM namespace 可写),
// 断言风格与 brief 一致。
// ../llm 则相反:controlGrants 只在 respond 时动态 import("./llm"),
// setup 链里没有它(llmEventListener 不静态依赖),vi.mock 工厂在
// respond 发生前早已注册,能干净拦截(spyOn + restoreAllMocks 对
// namespace 反复打补丁在全文件连跑时会失灵,单跑却过,改用工厂 mock)。

const runAgentMock = vi.hoisted(() => vi.fn());
vi.mock("../llm", async (importOriginal) => {
  const orig = await importOriginal<typeof import("../llm")>();
  return { ...orig, runAgent: runAgentMock };
});

// 2026-09-22(Task 8,spec §6.3):批准后分流回派发引擎。respondGrantRequest
// 动态 import("./handoffDispatch")(防环),vi.mock 工厂在 respond 发生前
// 早已注册,与 ../llm 同款拦截路径;真实引擎(模块级 store 订阅等副作用)
// 不加载。
const handoffMocks = vi.hoisted(() => ({
  takePendingDispatch: vi.fn(),
  clearPendingDispatch: vi.fn(),
  dispatchAgentTodoNow: vi.fn(),
  // 2026-10-10(感知底座 Task 6):批准分流的第二顺位消费者(汇报补跑)。
  takePendingReport: vi.fn(() => false),
  fireProgressReport: vi.fn(async () => {}),
  // 2026-10-10 round 2 review Important #1:拒绝分流的第二顺位清理。
  clearPendingReport: vi.fn(),
  // 2026-10-23 #129:newChatSession() 用例会经 stopAgent 动态 import
  // handoffDispatch 并调 settleQueueTurn —— 补一个 no-op,免掉「mock 缺导出」
  // 的 stderr 噪音(真实模块不可加载:它有模块级 store 订阅等副作用)。
  settleQueueTurn: vi.fn(),
}));
vi.mock("../handoffDispatch", () => handoffMocks);

import {
  __deferredResumeCountForTests,
  __deferredResumeGenerationCountForTests,
  __resetGrantsForTests,
  grantAgent,
  handleControlGrantRequest,
  hasPendingGrantRequest,
  healGrantMirrorFromRust,
  invalidateGrantMirror,
  isGranted,
  removeGrant,
  removePendingGrantRequest,
  respondGrantRequest,
  subscribeGrants,
} from "../controlGrants";
import { useStore, type TerminalTab } from "../store";
import { clearAllToasts, toast } from "../toast";
import {
  withSelfInducedStreamingReset,
  __resetStreamingResetMarkerForTests,
} from "../streamingReset";
import { toastWarningMock } from "../../test/setup";
import * as tauri from "../tauri";
import { newChatSession } from "../newChatSession";
import {
  applyAgentStatusSnapshot,
  __resetRunningAgentsForTests,
} from "../runningAgents";

/** 最小 TerminalTab(单 pane,pane.id === tab.id,同 interactionNotices.test)。 */
function mkTab(
  id: string,
  pane: { title: string; cwd: string; project?: string },
): TerminalTab {
  return {
    id,
    layout: { kind: "leaf", paneId: id },
    panes: {
      [id]: {
        id,
        sessionId: "",
        title: pane.title,
        cwd: pane.cwd,
        hasForeground: false,
        status: "alive",
        createdAt: 1,
        ...(pane.project ? { project: pane.project } : {}),
      },
    },
    activePaneId: id,
    createdAt: 1,
  };
}

/** 消息流里第一张(通常也是唯一新追加的)授权卡片。 */
function firstCard() {
  return useStore.getState().messages.find((m) => m.grantRequest);
}

describe("controlGrants", () => {
  beforeEach(() => {
    __resetGrantsForTests();
    __resetStreamingResetMarkerForTests();
    __resetRunningAgentsForTests();
    // 2026-10-23 #129(item 102):__resetGrantsForTests 只清本模块的 map,
    // 不动 toast 模块态 —— setup 的 toast mock 转发真实 toast.ts,真实 toast
    // 与其 5s 消失定时器会在用例间累积(断言安全但状态泄漏)。每例清空。
    clearAllToasts();
    // 全文件并发/顺序混跑时,其他测试可能把共享 store 的流式/存活态改脏;
    // 本测试只关心授权卡片流,显式复位这两个开关,避免 auto-resume 分支
    // 被意外跳过(R3 全量套件稳定性修复)。terminal.tabs 默认清空:
    // grantTabLabel 对查不到的 pane 回退裸 paneId。
    useStore.setState({
      messages: [],
      llmStreaming: false,
      shellAlive: true,
      // 2026-10-23 #129(item 117):补发闸现在按「关掉 coding 模式就不补发」
      // 处理(补出的回合没有 terminal_write)。本文件其余用例都在测补发
      // 机制本身,默认开 coding 模式;关模式的行为由专门用例覆盖。
      codingMode: true,
      terminal: { tabs: [], activeTabId: "" },
      // deferred resume 按卡片自带 wire conversation_id 对账(2026-10-23
      // #129),跨用例复位,防「会话已切换」用例留下的 c_other 污染后续用例。
      // 默认给非空会话;空串 / 缺字段会走 stale / fail-closed,由专门用例覆盖。
      currentConversationId: "c_test",
    });
    vi.spyOn(tauri, "controlGrantRespond").mockResolvedValue(undefined);
    // 授权落定会补 host 回合(2026-08-17):全文件拦掉 runAgent,
    // 否则任何 allow 用例都会把真实回合跑起来(污染 llmStreaming 等)。
    // 默认 resolve "started"(2026-10-23 deferred resume 起 fireGrantResume
    // 会对非 started 结局补 warning toast,缺省值不该触发那条可见性兜底)。
    runAgentMock.mockClear();
    runAgentMock.mockResolvedValue("started");
    toastWarningMock.mockClear();
    handoffMocks.takePendingDispatch.mockReset();
    handoffMocks.clearPendingDispatch.mockReset();
    handoffMocks.clearPendingReport.mockReset();
    handoffMocks.dispatchAgentTodoNow.mockReset();
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  // C 工作流 task2:授权请求不再弹全局 modal,改为 append 一张 pending
  // 卡片消息;在用户点卡片按钮之前不回写 Rust 侧。
  it("appends a pending grant card message", async () => {
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    const card = firstCard();
    expect(card?.grantRequest).toMatchObject({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      status: "pending",
    });
    expect(tauri.controlGrantRespond).not.toHaveBeenCalled();
  });

  it("supersedes the previous pending card of the same tab", async () => {
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9300,
      conversation_id: "c_test",
    });
    const cards = useStore.getState().messages.filter((m) => m.grantRequest);
    expect(cards[0].grantRequest?.status).toBe("superseded");
    expect(cards[1].grantRequest?.status).toBe("pending");
  });

  it("hasPendingGrantRequest:卡片未决策 true,决策后 false(2026-09-23 发版 review M-1 契约)", async () => {
    expect(hasPendingGrantRequest("tab-1")).toBe(false);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    expect(hasPendingGrantRequest("tab-1")).toBe(true);
    const card = firstCard()!;
    await respondGrantRequest(card.id, true);
    expect(hasPendingGrantRequest("tab-1")).toBe(false);
  });

  it("healGrantMirrorFromRust:从 control_grant_list 补镜像,查无该 tab / IPC 失败返回 false(2026-09-23 发版 review M-1′)", async () => {
    expect(isGranted("tab-1")).toBe(false);
    vi.spyOn(tauri, "controlGrantList").mockResolvedValue([
      { tab_id: "tab-1", agent_id: "kimi-code", pid: 9200, granted_at: 1 },
    ]);
    await expect(healGrantMirrorFromRust("tab-1")).resolves.toBe(true);
    expect(isGranted("tab-1")).toBe(true);
    expect(grantAgent("tab-1")).toBe("kimi-code");
    // 权威列表里没有该 tab:自愈失败,镜像不变。
    await expect(healGrantMirrorFromRust("tab-9")).resolves.toBe(false);
    expect(isGranted("tab-9")).toBe(false);
    // IPC 抛错:同样 false,不向上传。
    vi.spyOn(tauri, "controlGrantList").mockRejectedValue(new Error("ipc down"));
    await expect(healGrantMirrorFromRust("tab-1")).resolves.toBe(false);
  });

  it("respondGrantRequest(true) responds, flips granted, mirrors grant", async () => {
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    const card = firstCard()!;
    await respondGrantRequest(card.id, true);
    expect(tauri.controlGrantRespond).toHaveBeenCalledWith(
      "tab-1",
      "kimi-code",
      9200,
      true,
    );
    expect(
      useStore.getState().messages.find((m) => m.id === card.id)?.grantRequest
        ?.status,
    ).toBe("granted");
    expect(isGranted("tab-1")).toBe(true);
    expect(grantAgent("tab-1")).toBe("kimi-code");
  });

  it("respondGrantRequest(false) flips denied without mirroring", async () => {
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    const card = firstCard()!;
    await respondGrantRequest(card.id, false);
    expect(tauri.controlGrantRespond).toHaveBeenCalledWith(
      "tab-1",
      "kimi-code",
      9200,
      false,
    );
    expect(
      useStore.getState().messages.find((m) => m.id === card.id)?.grantRequest
        ?.status,
    ).toBe("denied");
    expect(isGranted("tab-1")).toBe(false);
  });

  // 2026-08-17 修复:授权落定自动补 host 回合 —— 此前用户点完允许还必须
  // 再发一句「已授权」agent 才会重试(请求授权的回合早已结束,授权动作
  // 只写 Rust 侧状态,LLM 无感知)。
  it("respondGrantRequest(true) 授权落定后自动补 host 回合请 agent 重试", async () => {
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    const card = firstCard()!;
    await respondGrantRequest(card.id, true);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1), { timeout: 5_000 });
    const arg = runAgentMock.mock.calls[0]![0];
    expect(arg.messageKind).toBe("host");
    expect(arg.userText).toContain("重试");
    expect(arg.userText).toContain("kimi-code");
    // 2026-09-07(简单有效):displayText 只含一句事实,不含 LLM 指令。
    // 2026-09-07(review round-3 G-3):displayText 不再重复卡片终态行的
    // agent/tab 细节(卡片已展示),只留「继续」语义。
    expect(arg.displayText).toBe("已授权,正在让 AI 继续…");
    expect(arg.displayText).not.toContain("kimi-code");
    expect(arg.displayText).not.toContain("terminal_read");
  });

  it("respondGrantRequest(false) 拒绝时不补回合", async () => {
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    const card = firstCard()!;
    await respondGrantRequest(card.id, false);
    await new Promise((r) => setTimeout(r, 0)); // 让动态 import 有机会落地
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  // 2026-10-23 mid-turn 授权丢回合修复:回合在跑时授权落定,不再静默丢弃
  // 补回合 —— 登记 deferred resume,等 llmStreaming true→false 沿(回合
  // 结束)自动补发。旧假设「在途回合的下一次 terminal_write 会自然吃到新
  // 授权」不成立:典型场景里该回合说完「请授权」就结束了,没有下一次写入,
  // 授权后石沉大海(卡片却照样翻「已授权」)。
  it("回合在跑时授权落定:登记 deferred,回合结束后自动补 host 回合", async () => {
    const infoSpy = vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setLLMStreaming(true);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    const card = firstCard()!;
    await respondGrantRequest(card.id, true);
    await new Promise((r) => setTimeout(r, 0)); // 让动态 import 有机会落地
    // 流式中不立即补回合,但登记 deferred 并给用户可见提示。
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(isGranted("tab-1")).toBe(true); // 授权镜像照常写入
    expect(infoSpy).toHaveBeenCalledWith("已授权,当前回合结束后会自动让 AI 继续");
    // 回合结束(streaming true→false 沿)→ 补回合被触发。
    useStore.getState().setLLMStreaming(false);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1), { timeout: 5_000 });
    const arg = runAgentMock.mock.calls[0]![0];
    expect(arg.messageKind).toBe("host");
    expect(arg.userText).toContain("重试");
    expect(arg.userText).toContain("kimi-code");
    expect(arg.displayText).toBe("已授权,正在让 AI 继续…");
  });

  it("deferred 登记后同 tab 新授权请求到达(supersede)→ 保留登记,回合结束后照常补发", async () => {
    // 2026-10-23 review round-6 阻塞 1:supersede 只说明「旧 pid 的授权失效」,
    // 不说明「已登记的 deferred 补发无意义」—— 后者不自己执行写入,是在原
    // 会话里请 LLM 重试那次被暂停的写入,锚定会话而非 pid。静默丢弃等于把
    // 刚对用户说过的「回合结束后会自动让 AI 继续」作废。
    vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setLLMStreaming(true);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true);
    // agent 进程重启(pid 变),Rust 重发授权请求:镜像照旧失效。
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9300,
      conversation_id: "c_test",
    });
    expect(isGranted("tab-1")).toBe(false);
    // 但 deferred 保留:回合结束沿照常补发(新 pid 未授权时,补发里的
    // terminal_write 会再弹一张卡 —— 可见路径,不静默越权)。
    useStore.getState().setLLMStreaming(false);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1), { timeout: 5_000 });
    expect(runAgentMock.mock.calls[0]![0].messageKind).toBe("host");
    expect(toastWarningMock).not.toHaveBeenCalled();
  });

  it("invalidateGrantMirror(agent 重启)保留 deferred;removeGrant(显式撤销 / 关 pane)清除", async () => {
    vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setLLMStreaming(true);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await handleControlGrantRequest({
      tab_id: "tab-2",
      agent_id: "kimi-code",
      pid: 9300,
      conversation_id: "c_test",
    });
    const cards = useStore.getState().messages.filter((m) => m.grantRequest);
    await respondGrantRequest(
      cards.find((m) => m.grantRequest!.tab_id === "tab-1")!.id,
      true,
    );
    await respondGrantRequest(
      cards.find((m) => m.grantRequest!.tab_id === "tab-2")!.id,
      true,
    );
    // 两条登记都在:tab-1 走 handoffDispatch 的 agent 重启路径(保留),
    // tab-2 走 TabStrip 撤销 / 关 pane 路径(清除)。
    invalidateGrantMirror("tab-1");
    removeGrant("tab-2");
    useStore.getState().setLLMStreaming(false);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1), { timeout: 5_000 });
    await new Promise((r) => setTimeout(r, 0)); // 第二发若存在会在同一批微任务里落地
    expect(runAgentMock).toHaveBeenCalledTimes(1);
    // pane 不在 store.terminal 里 → 标签回退裸 paneId,可判别是哪一条补发。
    expect(runAgentMock.mock.calls[0]![0].userText).toContain("tab-1");
  });

  it("deferred 登记后撤销授权(removeGrant)→ 回合结束不再补发", async () => {
    vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setLLMStreaming(true);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true);
    removeGrant("tab-1"); // TabStrip 撤销入口
    useStore.getState().setLLMStreaming(false);
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  it("deferred 补发时会话已切换:丢弃 + manualContinue warning toast", async () => {
    vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setLLMStreaming(true);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true);
    // 登记后用户切到另一个**活着的**会话:该会话上下文里没有那次被暂停的
    // 写入 —— 丢弃,并给可执行指引(回到原会话)。2026-10-24 起 flush 与
    // 立即路径同口径,不再笼统说「随便发一句话」。
    useStore.getState().setCurrentConversationId("c_other");
    useStore.getState().setLLMStreaming(false);
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(toastWarningMock).toHaveBeenCalledWith(
      "这张授权卡属于另一个会话(IM / 远端),本会话不会自动补发;请回到原会话回复「继续」,或在本会话重新发起",
    );
  });

  it("shellAlive=false 时批准:不登记不补发 + warning toast(不再静默)", async () => {
    useStore.setState({ shellAlive: false });
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true);
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(isGranted("tab-1")).toBe(true); // 授权镜像照常写入
    expect(toastWarningMock).toHaveBeenCalledWith(
      "授权已记录,但未能自动继续;请随便发一句话(如「继续」)让 AI 重试",
    );
    // 不登记 deferred:即使之后 shellAlive 恢复 + 回合边沿到达也不补发。
    useStore.setState({ shellAlive: true });
    useStore.getState().setLLMStreaming(true);
    useStore.getState().setLLMStreaming(false);
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  it("deferred 补发撞 busy(同沿多 tab / IM 在途让位):重新登记,下一沿重试,不 toast", async () => {
    vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setLLMStreaming(true);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true);
    // 第一个沿:补发时另一回合已占位(runAgent 入口同步置 streaming,
    // llm.ts:318),本条拿 "busy" → 应重新登记而非 toast。
    runAgentMock.mockResolvedValueOnce("busy");
    useStore.getState().setLLMStreaming(false);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    await new Promise((r) => setTimeout(r, 0)); // 让重登记 microtask 落定
    expect(toastWarningMock).not.toHaveBeenCalled();
    // 占位的回合结束(下一对 streaming 沿)→ 重试成功补发。
    useStore.getState().setLLMStreaming(true);
    useStore.getState().setLLMStreaming(false);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(2), { timeout: 5_000 });
    expect(runAgentMock.mock.calls[1]![0].messageKind).toBe("host");
    expect(toastWarningMock).not.toHaveBeenCalled();
  });

  // 2026-10-23 review round-7 阻塞 1:flush 的触发条件「llmStreaming true→false
  // 沿」**不等于**「一个真实回合结束」—— host 回合的 conv-busy 预检自己会复位
  // streaming(llm.ts:416 / :426,setLLMStreaming(false) 后 return "busy" /
  // "failed"),凭空造出一条沿。单条登记不受影响(自造沿那一瞬 map 已空),
  // 但 ≥2 条登记会在无真实回合结束时被自造沿重新发射,重试预算被白白烧掉,
  // 与 MAX_DEFERRED_BUSY_RETRIES 承诺的「每个沿至多推进一格」相悖。
  // 测试手法:tab-2 的卡在 tab-1 的尝试窗口里批准(同窗口多 tab 先后批准
  // 的真实形态)—— 这样自造沿发生时 map 里恰好有另一条待办登记。
  // 注意不能在同一次 flush 里并发 fire 两条:vitest 对异步 vi.mock 工厂的
  // 并发动态 import 有竞态(实测第二次 import 会拿到真实模块),顺序推进
  // 才能稳定命中。
  // 2026-10-23 review round-8 阻塞 1:round-7 用「补发尝试在飞期间全局抑制」
  // 实现,连**真实**回合结束沿一起吞;round-8 改为按沿打标(见
  // src/lib/streamingReset.ts)—— 只有 runAgent 自己标记的那条自造沿被跳过。
  // 本用例锁「自造沿不驱动补发」这一侧;llm 侧的标记接线由 llm.test.ts 的
  // host_turn_skipped 用例锁,「真实沿照常触发」由下一条用例锁。
  it("两条 deferred + conv-busy 自造沿:自造沿不重新发射待办登记(预算不被烧光)", async () => {
    vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setLLMStreaming(true);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true); // deferred: tab-1
    await handleControlGrantRequest({
      tab_id: "tab-2",
      agent_id: "kimi-code",
      pid: 9300,
      conversation_id: "c_test",
    });
    const card2 = useStore
      .getState()
      .messages.find(
        (m) => m.grantRequest?.tab_id === "tab-2" && m.grantRequest.status === "pending",
      )!;
    // 复刻 llm.ts 的 conv-busy 预检:每次尝试都先翻一对 streaming 沿
    // (true → false)再返回 "busy" —— false 那一沿由 runAgent 打标(自造沿)。
    runAgentMock.mockImplementation(async () => {
      useStore.getState().setLLMStreaming(true);
      withSelfInducedStreamingReset(() =>
        useStore.getState().setLLMStreaming(false),
      );
      return "busy";
    });
    // 第一次尝试:先切回流式(让 tab-2 的批准走 deferred 登记),再翻
    // false —— 这条自造沿发生时 tab-2 正待办。
    runAgentMock.mockImplementationOnce(async () => {
      useStore.getState().setLLMStreaming(true);
      await respondGrantRequest(card2.id, true); // deferred: tab-2
      withSelfInducedStreamingReset(() =>
        useStore.getState().setLLMStreaming(false),
      ); // 自造沿
      return "busy";
    });
    // 真实回合结束:tab-1 尝试一次
    useStore.getState().setLLMStreaming(false);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1), { timeout: 5_000 });
    await new Promise((r) => setTimeout(r, 100));
    // 自造沿被丢弃:tab-2 没有被发射(否则它的尝试又会造沿发射 tab-1,
    // 一圈圈把两条的重试预算烧光)
    expect(runAgentMock).toHaveBeenCalledTimes(1);
    expect(toastWarningMock).not.toHaveBeenCalled();
    // tab-2 的登记仍在:撤掉 tab-1 后,下一个真实沿只发射 tab-2(一次
    // 单发,避免同沿并发 fire —— 见上方 vitest 动态 import 竞态说明)。
    removeGrant("tab-1");
    useStore.getState().setLLMStreaming(true);
    useStore.getState().setLLMStreaming(false);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(2), { timeout: 5_000 });
    await new Promise((r) => setTimeout(r, 100));
    expect(runAgentMock).toHaveBeenCalledTimes(2);
  });

  // 2026-10-23 review round-8 阻塞 1(另一侧):补发尝试**在飞期间**到达的
  // 真实回合结束沿必须照常触发 deferred。round-7 的全局计数会把它吞掉 ——
  // 非 busy 登记无 TTL,被吞的条目可能永远等不到下一个沿。
  it("补发尝试在飞期间的真实回合结束沿照常触发 deferred(不被尝试窗口吞掉)", async () => {
    vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setLLMStreaming(true);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true); // deferred: tab-1
    // tab-1 的补发尝试永不落定:模拟 llm_chat 挂起 / 回合主体跨过下一次
    // 真实回合结束沿(round-7 的计数在这段时间里恒 > 0)。
    let releaseAttempt!: () => void;
    runAgentMock.mockImplementationOnce(
      () =>
        new Promise<string>((resolve) => {
          releaseAttempt = () => resolve("started");
        }),
    );
    useStore.getState().setLLMStreaming(false); // 真实沿 1 → 起跑 tab-1(在飞)
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1), { timeout: 5_000 });

    // 尝试仍在飞:期间第二张卡批准(补发回合已把流式置回 true)→ 登记 tab-2。
    useStore.getState().setLLMStreaming(true);
    await handleControlGrantRequest({
      tab_id: "tab-2",
      agent_id: "kimi-code",
      pid: 9300,
      conversation_id: "c_test",
    });
    const card2 = useStore
      .getState()
      .messages.find(
        (m) => m.grantRequest?.tab_id === "tab-2" && m.grantRequest.status === "pending",
      )!;
    await respondGrantRequest(card2.id, true);

    // 真实回合结束沿(未打标):必须照常 flush 并发射 tab-2。
    useStore.getState().setLLMStreaming(false);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(2), { timeout: 5_000 });
    expect(runAgentMock.mock.calls[1]![0].userText).toContain("kimi-code");
    expect(toastWarningMock).not.toHaveBeenCalled();
    releaseAttempt();
  });

  it("deferred 连续撞 busy 超上限(3 次重试):放弃 + warning toast(不再无限挂账)", async () => {
    vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setLLMStreaming(true);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true);
    runAgentMock.mockResolvedValue("busy"); // 每个沿都撞 busy
    // 初始补发 + 3 次重试 = 4 次 fire,第 4 次撞 busy 后放弃。
    for (let i = 0; i < 4; i++) {
      useStore.getState().setLLMStreaming(true);
      useStore.getState().setLLMStreaming(false);
      await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(i + 1), { timeout: 5_000 });
      await new Promise((r) => setTimeout(r, 0)); // 让重登记/放弃 microtask 落定
    }
    expect(toastWarningMock).toHaveBeenCalledWith(
      "授权已记录,但未能自动继续;请随便发一句话(如「继续」)让 AI 重试",
    );
    // 放弃后不再登记:再来一个沿也不补发。
    useStore.getState().setLLMStreaming(true);
    useStore.getState().setLLMStreaming(false);
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).toHaveBeenCalledTimes(4);
  });

  it("busy 重试链超 5 分钟 TTL:放弃 + warning toast(不拿陈旧上下文补发)", async () => {
    vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setLLMStreaming(true);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true);
    runAgentMock.mockResolvedValueOnce("busy");
    useStore.getState().setLLMStreaming(false); // 沿 1 → busy → 重登记(带 expiresAt)
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    await new Promise((r) => setTimeout(r, 0)); // 让重登记落定
    // 时间推进 6 分钟(> 5min TTL):沿 2 触发时按过期处置,不再 fire。
    // flush 的 TTL 分支与 toast 都是同步的,断言前即可还原 Date.now
    // (避免 mock 全局时钟干扰 vi.waitFor 的轮询)。
    const realNow = Date.now();
    const nowSpy = vi.spyOn(Date, "now").mockReturnValue(realNow + 6 * 60 * 1000);
    useStore.getState().setLLMStreaming(true);
    useStore.getState().setLLMStreaming(false);
    nowSpy.mockRestore();
    expect(toastWarningMock).toHaveBeenCalledWith(
      "授权已记录,但未能自动继续;请随便发一句话(如「继续」)让 AI 重试",
    );
    expect(runAgentMock).toHaveBeenCalledTimes(1);
  });

  // 2026-10-23 #129(item 99/106):老持久化卡 / peer 卡没有 wire 会话字段 ——
  // 批准后 fail-closed:不猜会话、不补发,只给「手动发一句」提示(授权本身
  // 已落 Rust,发一句话即可继续)。
  it("卡片缺 conversation_id(老卡 / peer 卡):不补发,只给手动继续提示", async () => {
    const msgId = useStore.getState().pushMessage({
      role: "assistant",
      content: "",
      grantRequest: {
        tab_id: "tab-1",
        tab_label: "tab-1",
        agent_id: "kimi-code",
        pid: 9200,
        status: "pending",
      },
    });
    await respondGrantRequest(msgId, true);
    await vi.waitFor(() =>
      expect(toastWarningMock).toHaveBeenCalledWith(
        "授权已记录,但未能自动继续;请随便发一句话(如「继续」)让 AI 重试",
      ),
    );
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).not.toHaveBeenCalled();
    // 授权本身照常落镜像(写权限仍生效,只是不自动续聊)。
    expect(isGranted("tab-1")).toBe(true);
  });

  it("deferred 登记后 stopAgent 式中止(沿触发后 conv 才清):fire 时刻复核拦下 + toast", async () => {
    vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setCurrentConversationId("c_turn");
    useStore.getState().setLLMStreaming(true);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      // 卡片锚点是 wire 会话(此刻 = c_turn),不是点击时刻的当前会话。
      conversation_id: "c_turn",
    });
    await respondGrantRequest(firstCard()!.id, true); // 登记 conv = c_turn
    // 模拟 stopAgent 的真实顺序(llm.ts:1035 → :1052):先翻 streaming
    // false(flush 沿此刻同步触发,conv 还是 c_turn,flush 同步对账通过),
    // 再清 conv —— 动态 import 微任务落地时读到 "",必须拦下,否则补发
    // 会落进一个零上下文的新会话。
    useStore.getState().setLLMStreaming(false);
    useStore.getState().setCurrentConversationId("");
    await vi.waitFor(() =>
      expect(toastWarningMock).toHaveBeenCalledWith(
        "授权已记录,但未能自动继续;请随便发一句话(如「继续」)让 AI 重试",
      ),
    );
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  it("busy 重登记不覆盖同 tab 更新登记(新卡批准后旧回调才到达)", async () => {
    vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setCurrentConversationId("c_1");
    useStore.getState().setLLMStreaming(true);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_1",
    });
    await respondGrantRequest(firstCard()!.id, true); // 条目 A(conv c_1)
    // 旧条目补发挂起:手动控制 busy 返回时机。
    let resolveBusy!: (o: string) => void;
    runAgentMock.mockImplementationOnce(
      () =>
        new Promise<string>((res) => {
          resolveBusy = res;
        }),
    );
    useStore.getState().setLLMStreaming(false); // flush A → fire 挂起
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    // 挂起期间:切会话 + 新卡批准 → 新条目 B(conv c_2)。
    useStore.getState().setCurrentConversationId("c_2");
    useStore.getState().setLLMStreaming(true);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9300,
      conversation_id: "c_2",
    });
    const pendingCard = useStore
      .getState()
      .messages.find((m) => m.grantRequest?.status === "pending")!;
    await respondGrantRequest(pendingCard.id, true);
    // 旧条目的 busy 返回:has() 防护不得用 A(c_1)覆盖 B(c_2)。
    resolveBusy("busy");
    await new Promise((r) => setTimeout(r, 0));
    // 下一沿:B 正常补发;若被 A 顶掉会按 c_1 ≠ c_2 判 stale + toast。
    useStore.getState().setLLMStreaming(false);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(2), { timeout: 5_000 });
    expect(runAgentMock.mock.calls[1]![0].messageKind).toBe("host");
    expect(toastWarningMock).not.toHaveBeenCalled();
  });

  it("deferred 补发时凭据被清:no_credential → warning toast,不起回合", async () => {
    vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setLLMStreaming(true);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true);
    // 用户中途清了 key(远程非本地端点 + 空 key = 无可用凭据)。
    // before/after:llm 状态不在本文件 beforeEach 的复位范围,必须
    // try/finally 还原,否则后续用例全部命中凭据闸。
    const prevLLM = useStore.getState().llm;
    try {
      useStore.setState({
        llm: {
          ...prevLLM,
          provider: "openai-compatible",
          baseUrl: "https://api.example.com/v1",
          apiKey: "",
        },
      });
      useStore.getState().setLLMStreaming(false);
      await vi.waitFor(() =>
        expect(toastWarningMock).toHaveBeenCalledWith(
          "已授权,但当前模型缺少可用凭据;配置好凭据后再发一句话让 AI 重试",
        ),
      );
      expect(runAgentMock).not.toHaveBeenCalled();
    } finally {
      useStore.setState({ llm: prevLLM });
    }
  });

  it("新会话(chatSessionId 变)清 deferred:不补发,但给 info 提示(不再静默)", async () => {
    const infoSpy = vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setLLMStreaming(true);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true); // 登记
    useStore.getState().startNewChatSession(); // chatSessionId 变 → 清 deferred
    // 2026-10-23 review round-8 阻塞 2:用户已被承诺「回合结束后自动继续」,
    // 无声作废等于骗人 —— 有登记才提示(常规新会话不打扰)。
    expect(infoSpy).toHaveBeenCalledWith(
      "已切换到新会话,之前排队的「自动继续」已取消;在新会话里发一句话即可让 AI 重试",
    );
    useStore.getState().setLLMStreaming(false); // 沿到达时无账可补
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).not.toHaveBeenCalled();
    // 不是 warning 级:授权已落 Rust,发一句话即可继续。
    expect(toastWarningMock).not.toHaveBeenCalled();
  });

  it("新会话且无 deferred:不冒 sessionDropped 提示", async () => {
    const infoSpy = vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().startNewChatSession();
    expect(infoSpy).not.toHaveBeenCalled();
  });

  it("立即路径:点击后、补发前会话已切换 → 不补发 + toast(fire 时刻复核)", async () => {
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    const card = firstCard()!;
    useStore.getState().setCurrentConversationId("c_click");
    // await controlGrantRespond 挂起,模拟「点击后立刻新会话」。
    let release!: () => void;
    vi.mocked(tauri.controlGrantRespond).mockImplementation(
      () =>
        new Promise<void>((res) => {
          release = res;
        }),
    );
    const pending = respondGrantRequest(card.id, true);
    useStore.getState().setCurrentConversationId("c_other");
    release();
    await pending;
    // 2026-10-24:卡片锚点(c_test)≠ 当前会话(c_other)→ 可执行指引。
    await vi.waitFor(() =>
      expect(toastWarningMock).toHaveBeenCalledWith(
        "这张授权卡属于另一个会话(IM / 远端),本会话不会自动补发;请回到原会话回复「继续」,或在本会话重新发起",
      ),
    );
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  // 2026-10-23 #129(item 98):补发闸按目标 pane 存活判定;终端镜像里查不到
  // 该 pane 时退回全局 shellAlive(卡片来自已关闭 pane / 镜像未建好)。本用例
  // 覆盖的正是这条兜底:镜像为空 → 读全局标志。
  it("deferred 补发时目标 pane 未知且全局 shellAlive=false:丢弃 + warning toast", async () => {
    vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setLLMStreaming(true);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true);
    useStore.setState({ shellAlive: false }); // 登记后、沿触发前活动 pane EOF
    useStore.getState().setLLMStreaming(false);
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(toastWarningMock).toHaveBeenCalledWith(
      "授权已记录,但未能自动继续;请随便发一句话(如「继续」)让 AI 重试",
    );
  });

  // 2026-10-23 review round-6 阻塞 2:"busy" 不是终态 —— 立即路径与 deferred
  // 路径必须对称。点击时刻还没在流式,但 await 窗口里别的回合可能已起跑
  // (runAgent 入口同步置 streaming,llm.ts:318),或同会话有 IM 回合在途
  // (host_turn_skipped,llm.ts:759)。此前立即路径把它当失败 toast 放弃,
  // 而 deferred 路径本可以等它过去。
  it("立即路径 runAgent 返回 busy:登记 deferred 等下一沿重试,不 toast 放弃", async () => {
    const infoSpy = vi.spyOn(toast, "info").mockImplementation(() => {});
    runAgentMock.mockResolvedValueOnce("busy");
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    await new Promise((r) => setTimeout(r, 0)); // 让登记 microtask 落定
    expect(toastWarningMock).not.toHaveBeenCalled();
    expect(infoSpy).toHaveBeenCalledWith("已授权,当前回合结束后会自动让 AI 继续");
    // 占位的回合结束(下一对 streaming 沿)→ 重试成功补发。
    useStore.getState().setLLMStreaming(true);
    useStore.getState().setLLMStreaming(false);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(2), { timeout: 5_000 });
    expect(runAgentMock.mock.calls[1]![0].messageKind).toBe("host");
    expect(toastWarningMock).not.toHaveBeenCalled();
  });

  it("立即路径 runAgent 返回 failed:warning toast 兜底,不再静默", async () => {
    runAgentMock.mockResolvedValueOnce("failed");
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    await vi.waitFor(() =>
      expect(toastWarningMock).toHaveBeenCalledWith(
        "授权已记录,但未能自动继续;请随便发一句话(如「继续」)让 AI 重试",
      ),
    );
    // 终态失败不登记 deferred:再来一个沿也不补发。
    useStore.getState().setLLMStreaming(true);
    useStore.getState().setLLMStreaming(false);
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).toHaveBeenCalledTimes(1);
  });

  // 携带项(Task 3):respond 的 await controlGrantRespond 期间,同一 tab 的
  // 新请求会把旧卡翻 superseded(handleControlGrantRequest)。旧 respond
  // 返回后不能再回写 granted/denied(会覆盖 superseded),也不能把旧 pid
  // 写进授权镜像。
  it("respond 的 await 期间被 superseded 时不回写状态、不写镜像", async () => {
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    const card = firstCard()!;
    let release!: () => void;
    vi.mocked(tauri.controlGrantRespond).mockImplementation(
      () =>
        new Promise<void>((resolve) => {
          release = resolve;
        }),
    );
    const pending = respondGrantRequest(card.id, true);
    // await 期间:新请求到达,旧卡翻 superseded
    useStore.getState().updateMessage(card.id, {
      grantRequest: { ...card.grantRequest!, status: "superseded" },
    });
    release();
    await pending;
    expect(
      useStore.getState().messages.find((m) => m.id === card.id)?.grantRequest
        ?.status,
    ).toBe("superseded");
    expect(isGranted("tab-1")).toBe(false);
  });

  it("respondGrantRequest on a non-pending card is a no-op", async () => {
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    const card = firstCard()!;
    await respondGrantRequest(card.id, true);
    vi.mocked(tauri.controlGrantRespond).mockClear();
    await respondGrantRequest(card.id, false);
    expect(tauri.controlGrantRespond).not.toHaveBeenCalled();
    // 已落定的卡片状态不被二次点击覆盖
    expect(
      useStore.getState().messages.find((m) => m.id === card.id)?.grantRequest
        ?.status,
    ).toBe("granted");
  });

  // P2-6 (2026-08-16): 同一 tab 再次收到授权请求,说明 Rust 侧
  // is_granted 已判否(agent 重启 pid 变了)——新卡片等待期间旧镜像
  // 必须立即清掉,不能让角标继续显示对已退出进程的旧授权。
  it("再次收到授权请求时先清旧镜像", async () => {
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "claude-code",
      pid: 8152,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true);
    expect(isGranted("tab-1")).toBe(true);

    // agent 重启(pid 8152 → 9000),Rust 重发授权请求;用户尚未在新
    // 卡片上决定时,旧镜像就应已清除。
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "claude-code",
      pid: 9000,
      conversation_id: "c_test",
    });
    expect(isGranted("tab-1")).toBe(false);
  });

  // 2026-09-22(Task 8,spec §6.3,断层 3 修复):有待派发登记的批准分流回
  // 派发引擎重走完整派发(带验收接线),不起裸补回合 —— 裸补回合会把任务
  // 写进 pane 执行而队列停留在 pending 无验收。
  it("批准分流:有待派发登记时重走派发引擎,不起裸补回合", async () => {
    handoffMocks.takePendingDispatch.mockReturnValue("it_1");
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    const card = firstCard()!;
    await respondGrantRequest(card.id, true);
    await vi.waitFor(() =>
      expect(handoffMocks.dispatchAgentTodoNow).toHaveBeenCalledWith("it_1"));
    expect(handoffMocks.takePendingDispatch).toHaveBeenCalledWith("tab-1");
    // 裸补回合(既有 auto-resume)不得起火。
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(isGranted("tab-1")).toBe(true); // 授权镜像照常写入
  });

  it("批准分流:无待派发登记仍走既有裸补回合(回归保护)", async () => {
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    const card = firstCard()!;
    await respondGrantRequest(card.id, true);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));
    expect(handoffMocks.dispatchAgentTodoNow).not.toHaveBeenCalled();
  });

  it("拒绝分流:清掉待派发登记,不补回合", async () => {
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    const card = firstCard()!;
    await respondGrantRequest(card.id, false);
    await vi.waitFor(() =>
      expect(handoffMocks.clearPendingDispatch).toHaveBeenCalledWith("tab-1"));
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(handoffMocks.dispatchAgentTodoNow).not.toHaveBeenCalled();
  });

  // 2026-10-10 round 2 review Important #1:待汇报登记与待派发同款 —
  // 拒绝授权卡必须连带清,否则悬挂登记被后续无关批准误消费
  // (takePendingReport 命中 → 补跑汇总,把「请汇报进展」写进 agent)。
  it("拒绝分流:待汇报登记一并清除(后续无关批准不再误消费)", async () => {
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    const card = firstCard()!;
    await respondGrantRequest(card.id, false);
    await vi.waitFor(() =>
      expect(handoffMocks.clearPendingReport).toHaveBeenCalledWith("tab-1"));
    // 拒绝路径不得触发任何补跑 / 补回合。
    expect(handoffMocks.fireProgressReport).not.toHaveBeenCalled();
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  it("removeGrant 清除镜像", async () => {
    await handleControlGrantRequest({
      tab_id: "tab-2",
      agent_id: "opencode",
      pid: 1,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true);
    removeGrant("tab-2");
    expect(isGranted("tab-2")).toBe(false);
  });

  // 孤儿对账(2026-08-17 修复):startNewChatSession 清空 messages 后,
  // Rust 侧仍在等 control_grant_respond —— 卡片必须自动重发,
  // 用户在新会话里仍能做出决策(响应的是原 tab/agent/pid)。
  it("新会话清空 messages 后 pending 卡片自动重发,用户仍可 respond", async () => {
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    useStore.getState().startNewChatSession();
    const card = firstCard();
    expect(card?.grantRequest).toMatchObject({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      status: "pending",
    });
    await respondGrantRequest(card!.id, true);
    expect(tauri.controlGrantRespond).toHaveBeenCalledWith(
      "tab-1",
      "kimi-code",
      9200,
      true,
    );
    expect(isGranted("tab-1")).toBe(true);
  });

  // 同一对账逻辑覆盖 capMessages 淘汰路径:卡片被挤出 1000 条上限后
  // 自动重发,不会孤儿化 Rust 侧的等待。
  it("capMessages 淘汰 pending 卡片后自动重发", async () => {
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    const st = useStore.getState();
    for (let i = 0; i < 1001; i++) {
      st.pushMessage({ role: "user", content: `m${i}` });
    }
    const cards = useStore.getState().messages.filter((m) => m.grantRequest);
    expect(cards).toHaveLength(1);
    expect(cards[0]!.grantRequest?.status).toBe("pending");
    await respondGrantRequest(cards[0]!.id, false);
    expect(tauri.controlGrantRespond).toHaveBeenCalledWith(
      "tab-1",
      "kimi-code",
      9200,
      false,
    );
  });

  // P1 task7: subscribeGrants 是 TabStrip 角标的重渲染数据源,
  // 授权/撤销都必须通知订阅者。
  it("subscribeGrants 在授权/撤销时通知", async () => {
    const seen: string[] = [];
    const unsub = subscribeGrants(() => seen.push("tick"));
    await handleControlGrantRequest({
      tab_id: "tab-7",
      agent_id: "opencode",
      pid: 42,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true);
    expect(seen.length).toBe(1);
    removeGrant("tab-7");
    expect(seen.length).toBe(2);
    unsub();
    // 退订后不再通知
    removeGrant("tab-7"); // 幂等:不存在时不通知
    expect(seen.length).toBe(2);
  });

  // round-2 review Important-1:两个 tab 同时孤儿(新会话一次性清空
  // messages)。旧实现对账循环带着进入时的 st 快照迭代:处理 tabA 时
  // pushMessage 同步触发嵌套对账,嵌套调用已补过 tabB 的卡;外层继续
  // 迭代 tabB 时快照里找不到新 msgId → 先 delete 掉嵌套刚注册的条目再
  // 补第二张卡 → 重复卡 + 一条无人跟踪的野卡。修复:每次对账只补一张
  // 卡就返回,嵌套调用拿最新 state 依次处理其余孤儿。
  it("两个 tab 同时孤儿:新会话重置后各补恰好一张卡,map 跟踪存活 msgId", async () => {
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await handleControlGrantRequest({
      tab_id: "tab-2",
      agent_id: "claude-code",
      pid: 9300,
      conversation_id: "c_test",
    });
    useStore.getState().startNewChatSession();
    const cards = useStore.getState().messages.filter((m) => m.grantRequest);
    expect(cards).toHaveLength(2);
    expect(cards.map((c) => c.grantRequest?.tab_id).sort()).toEqual([
      "tab-1",
      "tab-2",
    ]);
    expect(cards.every((c) => c.grantRequest?.status === "pending")).toBe(true);
    // map 跟踪的是补发后存活的 msgId:两张卡都能正常 respond
    for (const card of cards) {
      await respondGrantRequest(card.id, true);
    }
    expect(tauri.controlGrantRespond).toHaveBeenCalledWith(
      "tab-1",
      "kimi-code",
      9200,
      true,
    );
    expect(tauri.controlGrantRespond).toHaveBeenCalledWith(
      "tab-2",
      "claude-code",
      9300,
      true,
    );
    expect(isGranted("tab-1")).toBe(true);
    expect(isGranted("tab-2")).toBe(true);
  });

  // round-2 review Important-2:关 tab 清掉 pending 请求后,messages
  // 重置不得复活指向死 tab 的卡(此前 pendingRequests 没人清,僵尸条目
  // 会被孤儿对账补卡)。
  it("关 tab 清掉 pending 请求:messages 重置不复活该 tab 的卡", async () => {
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    removePendingGrantRequest("tab-1"); // closeTabCore 的清理动作
    useStore.getState().startNewChatSession();
    expect(
      useStore.getState().messages.filter((m) => m.grantRequest),
    ).toHaveLength(0);
    // 幂等:再清一次不炸
    removePendingGrantRequest("tab-1");
  });

  // 2026-10-01:授权卡片 {{tab}} 组合可辨识标签 —— pane 默认标题是进程名
  // (多个 tab 同叫「kimi」无法区分),标签必须带上实例 ID 与项目/cwd 尾段。
  it("tab_label:已登记实例 → 实例 ID + 项目(cwd 尾段)", async () => {
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("tab-1", {
            title: "kimi",
            cwd: "/Users/u/Downloads/github/example-project",
            project: "deploy",
          }),
        ],
        activeTabId: "",
      },
    });
    applyAgentStatusSnapshot([
      {
        tab_id: "tab-1",
        agent_id: "kimi-code",
        display_name: "Kimi Code",
        state: "idle",
        excerpt: "",
        options: [],
      },
    ]);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    expect(firstCard()?.grantRequest?.tab_label).toBe(
      "Kimi Code #1 · deploy(example-project)",
    );
  });

  it("tab_label:未登记实例、无项目 → pane 标题 + cwd 尾段", async () => {
    useStore.setState({
      terminal: {
        tabs: [
          mkTab("tab-1", {
            title: "kimi",
            cwd: "/Users/u/Downloads/github/kaya-repo",
          }),
        ],
        activeTabId: "",
      },
    });
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    expect(firstCard()?.grantRequest?.tab_label).toBe("kimi · kaya-repo");
  });

  it("tab_label:pane 不存在 → 回退裸 paneId", async () => {
    await handleControlGrantRequest({
      tab_id: "ghost",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    expect(firstCard()?.grantRequest?.tab_label).toBe("ghost");
  });

  // ── 2026-10-23 #129 收口(会话锚点 / 闸序 / 可见性)──────────────────────

  // item 99 + 106:锚点取卡片自带的 wire conversation_id。旧实现取「点击
  // 时刻的 currentConversationId」—— 用户切过会话后点击,补发会落进当前
  // 会话(卡片所属会话里没有那次被暂停的写入)。
  it("补回合锚点用卡片自带 wire 会话,而不是点击时刻的当前会话", async () => {
    vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setCurrentConversationId("c_wire");
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_wire",
    });
    // 用户切到另一个会话后点卡:旧实现会锚 c_other(等于当前会话)并补发。
    useStore.getState().setCurrentConversationId("c_other");
    await respondGrantRequest(firstCard()!.id, true);
    // 2026-10-24:卡片属于别的会话时给**可执行**指引(回到原会话),不再说
    // 「随便发一句话」—— 在本会话发再多也不会让那次写入续上。
    await vi.waitFor(() =>
      expect(toastWarningMock).toHaveBeenCalledWith(
        "这张授权卡属于另一个会话(IM / 远端),本会话不会自动补发;请回到原会话回复「继续」,或在本会话重新发起",
      ),
    );
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  // item 98:补发闸按**目标 pane** 存活判定 —— 全局 shellAlive 是活动 pane
  // 的标志,活动 pane 卡死不该拖累被授权的健康 pane。
  it("目标 pane 存活即补发:全局 shellAlive=false 不再阻断", async () => {
    vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.setState({
      shellAlive: false, // 活动 pane 卡 false
      terminal: {
        tabs: [mkTab("tab-1", { title: "kimi", cwd: "/tmp/x" })],
        activeTabId: "", // 活动 tab 不是 tab-1
      },
    });
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1), { timeout: 5_000 });
    expect(toastWarningMock).not.toHaveBeenCalled();
  });

  it("目标 pane 已 dead:不补发 + warning toast(不登记 deferred)", async () => {
    vi.spyOn(toast, "info").mockImplementation(() => {});
    const dead = mkTab("tab-1", { title: "kimi", cwd: "/tmp/x" });
    dead.panes["tab-1"]!.status = "dead";
    useStore.setState({ terminal: { tabs: [dead], activeTabId: "" } });
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true);
    expect(__deferredResumeCountForTests()).toBe(0);
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(toastWarningMock).toHaveBeenCalledWith(
      "授权已记录,但未能自动继续;请随便发一句话(如「继续」)让 AI 重试",
    );
  });

  it("点击时当前会话为空串(⏹ 后):走手动继续指引,不误判为「别的会话」", async () => {
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    useStore.getState().setCurrentConversationId("");
    await respondGrantRequest(firstCard()!.id, true);
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(toastWarningMock).toHaveBeenCalledWith(
      "授权已记录,但未能自动继续;请随便发一句话(如「继续」)让 AI 重试",
    );
  });

  it("卡片 conversation_id 为空串(派发路径的真实 wire 值):fail-closed 不补发", async () => {
    // pty_tauri 的 control_grant_request 对派发路径**刻意** emit 空串;
    // 空串不是真会话 id,不能当「卡片属于别的会话」指路。
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "",
    });
    useStore.getState().setCurrentConversationId("c_current");
    await respondGrantRequest(firstCard()!.id, true);
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(toastWarningMock).toHaveBeenCalledWith(
      "授权已记录,但未能自动继续;请随便发一句话(如「继续」)让 AI 重试",
    );
  });

  it("卡片空串 + 当前会话也空:不登记 deferred(不承诺「会自动继续」)", async () => {
    const infoSpy = vi.spyOn(toast, "info").mockImplementation(() => {});
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "",
    });
    useStore.getState().setLLMStreaming(true);
    await respondGrantRequest(firstCard()!.id, true);
    expect(__deferredResumeCountForTests()).toBe(0);
    expect(infoSpy).not.toHaveBeenCalled();
  });

  it("协调工作单独请求授权后交回Scheduler，不补Chat或要求手动发消息", async () => {
    const coordination = await import("../coordination");
    const authority = vi.spyOn(coordination,"coordinationSchedulingAuthority").mockResolvedValue({authority:"coordination",writer_epoch:1,tombstone:false});
    try {
      await handleControlGrantRequest({tab_id:"tab-1",agent_id:"kimi-code",pid:9200,conversation_id:""});
      await respondGrantRequest(firstCard()!.id,true);
      expect(runAgentMock).not.toHaveBeenCalled();
      expect(toastWarningMock).not.toHaveBeenCalled();
      expect(__deferredResumeCountForTests()).toBe(0);
    } finally {authority.mockRestore();}
  });

  it("镜像非空但目标 pane 已不在(被关掉):视为 dead,不补发", async () => {
    // 镜像里有别的 pane(说明终端模型已就绪),但卡片 pane 查不到 = 已关闭;
    // 此时不得退回全局 shellAlive(否则会给死 pane 补一个回合)。
    useStore.setState({
      shellAlive: true,
      terminal: {
        tabs: [mkTab("other-pane", { title: "shell", cwd: "/tmp" })],
        activeTabId: "",
      },
    });
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    useStore.getState().setCurrentConversationId("c_test");
    await respondGrantRequest(firstCard()!.id, true);
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(toastWarningMock).toHaveBeenCalledWith(
      "授权已记录,但未能自动继续;请随便发一句话(如「继续」)让 AI 重试",
    );
  });

  // item 105:flush 必须在 streaming 沿的同步段执行(抢第一个回合槽的前提)。
  it("flush 在 streaming 沿的同步段执行(同步取走条目,不排队微任务)", async () => {
    vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setLLMStreaming(true);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true);
    expect(__deferredResumeCountForTests()).toBe(1);
    useStore.getState().setLLMStreaming(false);
    // 不 await:若 flush 被改成 queueMicrotask / 异步,这里仍是 1。
    expect(__deferredResumeCountForTests()).toBe(0);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1), { timeout: 5_000 });
  });

  // item 101:普通「回合在途」条目也有宽松上限(30 分钟),挂死不再永久沉默。
  it("普通 deferred 条目超 30 分钟上限:放弃 + warning toast", async () => {
    vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setLLMStreaming(true);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true);
    const realNow = Date.now();
    const nowSpy = vi.spyOn(Date, "now").mockReturnValue(realNow + 31 * 60 * 1000);
    useStore.getState().setLLMStreaming(false);
    nowSpy.mockRestore();
    expect(toastWarningMock).toHaveBeenCalledWith(
      "授权已记录,但未能自动继续;请随便发一句话(如「继续」)让 AI 重试",
    );
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  // item 117:coding 模式关闭时补出的回合没有 terminal_write,不做无用功。
  it("coding 模式关闭:flush 不补发,给「开启 coding 模式」指引", async () => {
    vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setLLMStreaming(true);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true); // deferred
    useStore.setState({ codingMode: false });
    useStore.getState().setLLMStreaming(false);
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(toastWarningMock).toHaveBeenCalledWith(
      "授权已记录,但 coding 模式已关闭,自动补发的回合无法写入;开启 coding 模式后再发一句话让 AI 重试",
    );
  });

  // item 117(立即路径同款):不在 coding 模式时不发必然「做不了」的回合。
  it("coding 模式关闭:立即路径也不补发,只给指引", async () => {
    useStore.setState({ codingMode: false });
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true);
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(__deferredResumeCountForTests()).toBe(0);
    expect(toastWarningMock).toHaveBeenCalledWith(
      "授权已记录,但 coding 模式已关闭,自动补发的回合无法写入;开启 coding 模式后再发一句话让 AI 重试",
    );
  });

  // item 107:显式拒绝要尊重 —— 清掉同 pane 已登记的 deferred。
  it("拒绝新卡时清掉先前登记的 deferred(尊重显式拒绝)", async () => {
    vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setLLMStreaming(true);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true); // 登记
    expect(__deferredResumeCountForTests()).toBe(1);
    // supersede:agent 重启后新 pid 的卡到达,用户拒绝它。
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9300,
      conversation_id: "c_test",
    });
    const pending = useStore
      .getState()
      .messages.find((m) => m.grantRequest?.status === "pending")!;
    await respondGrantRequest(pending.id, false);
    expect(__deferredResumeCountForTests()).toBe(0);
    useStore.getState().setLLMStreaming(false);
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  // item 100:busy 重登记不再静默 —— 给「已排队」的中性提示。
  it("deferred busy 重登记:补一条「已排队」info toast", async () => {
    const infoSpy = vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setLLMStreaming(true);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true);
    runAgentMock.mockResolvedValueOnce("busy");
    useStore.getState().setLLMStreaming(false);
    await vi.waitFor(() =>
      expect(infoSpy).toHaveBeenCalledWith("已排队,等待当前回合结束"),
    );
    expect(toastWarningMock).not.toHaveBeenCalled();
  });

  // item 103:登记被 onlyIfAbsent 跳过时不得再承诺「会自动继续」。
  it("立即路径 busy 且已有登记被跳过:给中性排队文案,不承诺自动继续", async () => {
    const infoSpy = vi.spyOn(toast, "info").mockImplementation(() => {});
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    const card1 = firstCard()!;
    // 立即路径的补发在飞期间,另一张卡批准(在流式态 → 登记新条目),
    // 随后本条补发拿 "busy"。此时 tab-1 已有新登记,onlyIfAbsent 跳过。
    runAgentMock.mockImplementationOnce(async () => {
      useStore.getState().setLLMStreaming(true);
      await handleControlGrantRequest({
        tab_id: "tab-1",
        agent_id: "kimi-code",
        pid: 9300,
        conversation_id: "c_test",
      });
      const card2 = useStore
        .getState()
        .messages.filter((m) => m.grantRequest?.status === "pending")
        .pop()!;
      await respondGrantRequest(card2.id, true); // 登记新条目
      return "busy";
    });
    await respondGrantRequest(card1.id, true);
    await vi.waitFor(() =>
      expect(infoSpy).toHaveBeenCalledWith("已排队,等待当前回合结束"),
    );
    // 新条目的登记照常给「会自动继续」,被跳过的那条不给。
    expect(infoSpy).toHaveBeenCalledWith("已授权,当前回合结束后会自动让 AI 继续");
    expect(toastWarningMock).not.toHaveBeenCalled();
  });

  // item 112:await 期间卡片被清空(非 superseded)→ 授权已落 Rust 但补回合
  // 与镜像都没执行,必须可见。
  it.each([true, false])("await 期间卡片被清空:仅批准 %s 提示手动继续", async (allow) => {
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    const card = firstCard()!;
    let release!: () => void;
    vi.mocked(tauri.controlGrantRespond).mockImplementation(
      () =>
        new Promise<void>((res) => {
          release = res;
        }),
    );
    const pending = respondGrantRequest(card.id, allow);
    useStore.setState({ messages: [] }); // capMessages / 会话清空
    release();
    await pending;
    if (!allow) {
      expect(toastWarningMock).not.toHaveBeenCalled();
      return;
    }
    expect(toastWarningMock).toHaveBeenCalledWith(
      "授权已记录,但对应卡片已失效(会话已切换或被清理);请随便发一句话(如「继续」)让 AI 重试",
    );
  });

  // item 110:生产入口 newChatSession(= stopAgent + startNewChatSession)。
  // 流式中 /new 会先由 stopAgent 的沿触发 flush,会话随即被清 → fire 时刻
  // 判 stale,用户至少能看到一条可见提示(此前只覆盖 startNewChatSession
  // 这一较冷路径)。
  it("newChatSession()(含 stopAgent)在流式中清 deferred:至少一条可见提示", async () => {
    const infoSpy = vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setLLMStreaming(true);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true); // 登记
    newChatSession();
    await vi.waitFor(() =>
      expect(toastWarningMock).toHaveBeenCalledWith(
        "授权已记录,但未能自动继续;请随便发一句话(如「继续」)让 AI 重试",
      ),
    );
    // 至少一条可见提示(manualContinue 或 sessionDropped),不是静默丢弃。
    expect(toastWarningMock.mock.calls.length + infoSpy.mock.calls.length).toBeGreaterThan(0);
    await new Promise((r) => setTimeout(r, 0));
    expect(runAgentMock).not.toHaveBeenCalled();
    expect(__deferredResumeCountForTests()).toBe(0);
  });

  it.each(["busy", "failed", "stale"])("deferred fire 返回 %s 前撤销:旧回调不得重新登记", async (outcome) => {
    vi.spyOn(toast, "info").mockImplementation(() => {});
    useStore.getState().setLLMStreaming(true);
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    await respondGrantRequest(firstCard()!.id, true);
    let resolveBusy!: (outcome: string) => void;
    runAgentMock.mockImplementationOnce(
      () =>
        new Promise<string>((resolve) => {
          resolveBusy = resolve;
        }),
    );
    useStore.getState().setLLMStreaming(false);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));

    removeGrant("tab-1");
    toastWarningMock.mockClear();
    resolveBusy(outcome);
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(toastWarningMock).not.toHaveBeenCalled();

    expect(__deferredResumeCountForTests()).toBe(0);
  });

  it.each(["busy", "failed", "stale"])("立即 fire 返回 %s 前撤销:旧回调不得重新登记", async (outcome) => {
    vi.spyOn(toast, "info").mockImplementation(() => {});
    await handleControlGrantRequest({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      pid: 9200,
      conversation_id: "c_test",
    });
    let resolveBusy!: (outcome: string) => void;
    runAgentMock.mockImplementationOnce(
      () =>
        new Promise<string>((resolve) => {
          resolveBusy = resolve;
        }),
    );
    await respondGrantRequest(firstCard()!.id, true);
    await vi.waitFor(() => expect(runAgentMock).toHaveBeenCalledTimes(1));

    removeGrant("tab-1");
    toastWarningMock.mockClear();
    resolveBusy(outcome);
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(toastWarningMock).not.toHaveBeenCalled();

    expect(__deferredResumeCountForTests()).toBe(0);
  });
  it("respond→deferred→removeGrant回收代际，旧在飞回调不能复活登记", async () => {
    const approve = async () => {
      useStore.getState().setLLMStreaming(true);
      await handleControlGrantRequest({ tab_id: "tab-1", agent_id: "kimi-code", pid: 9200, conversation_id: "c_test" });
      const card = useStore.getState().messages.slice().reverse().find((message) => message.grantRequest?.status === "pending")!;
      await respondGrantRequest(card.id, true);
      expect(__deferredResumeCountForTests()).toBe(1);
      expect(__deferredResumeGenerationCountForTests()).toBe(1);
    };
    await approve();
    removeGrant("tab-1");
    expect(__deferredResumeCountForTests()).toBe(0);
    expect(__deferredResumeGenerationCountForTests()).toBe(0);

    await approve();
    let resolveOld!: (value: string) => void;
    runAgentMock.mockImplementationOnce(() => new Promise((resolve) => { resolveOld = resolve; }));
    useStore.getState().setLLMStreaming(false);
    await vi.waitFor(() => expect(resolveOld).toBeTypeOf("function"));
    removeGrant("tab-1");
    expect(__deferredResumeGenerationCountForTests()).toBe(1); // 尚有真实在飞引用。
    toastWarningMock.mockClear();
    resolveOld("busy");
    await vi.waitFor(() => expect(__deferredResumeGenerationCountForTests()).toBe(0));
    expect(__deferredResumeCountForTests()).toBe(0);
    expect(toastWarningMock).not.toHaveBeenCalled();
  });

});
