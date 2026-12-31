import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  __resetInteractionsForTests,
  answerInteraction,
  dismissInteraction,
  handleInteractionEvent,
  isInteractionWaiting,
  removeInteractionNotice,
  subscribeInteractions,
} from "../interactionNotices";
import { useStore, type TerminalTab } from "../store";
import * as tauri from "../tauri";
import {
  applyAgentStatusSnapshot,
  applyInteractionEvent,
  __resetRunningAgentsForTests,
} from "../runningAgents";

/** 最小 TerminalTab(单 pane,pane.id === tab.id,与 v31 迁移产物一致)。 */
function mkTab(id: string): TerminalTab {
  return {
    id,
    layout: { kind: "leaf", paneId: id },
    panes: {
      [id]: {
        id,
        sessionId: `session-${id}`,
        title: "shell",
        cwd: "/tmp",
        hasForeground: false,
        status: "alive",
        createdAt: 1,
      },
    },
    activePaneId: id,
    createdAt: 1,
  };
}

/** 消息流里第一张(通常也是唯一新追加的)交互通知卡片。 */
function firstCard() {
  return useStore.getState().messages.find((m) => m.interactionNotice);
}

function cardStatus(id: string) {
  return useStore.getState().messages.find((m) => m.id === id)?.interactionNotice
    ?.status;
}

function handleLiveInteractionEvent(event: Parameters<typeof handleInteractionEvent>[0]) {
  applyInteractionEvent({ ...event, options: event.options ?? [] });
  handleInteractionEvent(event);
}

describe("interactionNotices", () => {
  beforeEach(() => {
    __resetInteractionsForTests();
    __resetRunningAgentsForTests();
    useStore.setState({
      messages: [],
      // tab-1 存在于 terminal.tabs:tabLabel 用它把 tab_id 翻译成可读标题
      // ("shell"),没有时回落 tab_id。
      terminal: { tabs: [mkTab("tab-1")], activeTabId: "" },
    });
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  // 1. waiting(新 tab) → append pending 卡片 + 角标亮起。
  it("waiting(新 tab) append pending 卡片并亮角标", () => {
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "Allow write? [y/n]",
    });
    const card = firstCard();
    expect(card?.interactionNotice).toMatchObject({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "Allow write? [y/n]",
      status: "pending",
    });
    expect(isInteractionWaiting("tab-1")).toBe(true);
  });

  // 2. waiting(同 tab,内容变化) → 不新增卡片,原卡片 excerpt 更新;
  //    dismissed 的卡片被新内容翻回 pending + 角标恢复。
  it("waiting(同 tab) 更新原卡片 excerpt,不新增卡片", () => {
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "first",
    });
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "second",
    });
    const cards = useStore.getState().messages.filter((m) => m.interactionNotice);
    expect(cards).toHaveLength(1);
    expect(cards[0].interactionNotice?.excerpt).toBe("second");
    expect(cards[0].interactionNotice?.status).toBe("pending");
  });

  // 2026-08-18 review 缺陷 #10:同 tab 前台 agent 换了(如 kimi-code →
  // claude-code)后,新 waiting 到达必须回写卡片 agent 名 —— 此前更新
  // 分支只改 excerpt/options/status,漏了 agent_id,卡片一直显示旧 agent。
  it("waiting(同 tab,agent 已换) 回写卡片 agent 名", () => {
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "first",
    });
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "claude-code",
      excerpt: "second",
    });
    const cards = useStore.getState().messages.filter((m) => m.interactionNotice);
    expect(cards).toHaveLength(1);
    expect(cards[0].interactionNotice?.agent_id).toBe("claude-code");
  });

  // 2026-09-14 三处统一把手(final review I-2):通知卡片 tab_label
  // 优先用 runningAgents 的结构化实例 ID;未登记时回退 paneLabel。
  it("agent 已登记 runningAgents:新卡片 tab_label 是实例 ID", () => {
    applyAgentStatusSnapshot([
      {
        tab_id: "tab-1",
        agent_id: "kimi-code",
        display_name: "Kimi Code",
        state: "waiting",
        excerpt: "",
        options: [],
      },
    ]);
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "Allow write? [y/n]",
    });
    expect(firstCard()?.interactionNotice?.tab_label).toBe("Kimi Code #1");
  });

  it("agent 未登记 runningAgents:新卡片 tab_label 回退 paneLabel", () => {
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "Allow write? [y/n]",
    });
    // beforeEach 的 mkTab("tab-1") 标题是 "shell"
    expect(firstCard()?.interactionNotice?.tab_label).toBe("shell");
  });

  it("孤儿补卡同样优先实例 ID(登记后清 messages 触发对账)", () => {
    applyAgentStatusSnapshot([
      {
        tab_id: "tab-1",
        agent_id: "kimi-code",
        display_name: "Kimi Code",
        state: "waiting",
        excerpt: "",
        options: [],
      },
    ]);
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "first",
    });
    useStore.setState({ messages: [] }); // 触发孤儿对账补卡
    const card = firstCard();
    expect(card?.interactionNotice?.tab_label).toBe("Kimi Code #1");
  });

  it("dismissed 卡片被同 tab 新内容翻回 pending + 角标恢复", () => {
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "first",
    });
    dismissInteraction(firstCard()!.id);
    expect(isInteractionWaiting("tab-1")).toBe(false);

    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "second",
    });
    expect(cardStatus(firstCard()!.id)).toBe("pending");
    expect(isInteractionWaiting("tab-1")).toBe(true);
    expect(
      useStore.getState().messages.filter((m) => m.interactionNotice),
    ).toHaveLength(1);
  });

  // 3. resolved → 卡片翻 resolved + 角标清除。
  it("resolved 翻卡片为 resolved 并清角标", () => {
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "x",
    });
    const id = firstCard()!.id;
    handleInteractionEvent({
      kind: "resolved",
      tab_id: "tab-1",
      agent_id: "",
      excerpt: "",
    });
    expect(cardStatus(id)).toBe("resolved");
    expect(isInteractionWaiting("tab-1")).toBe(false);
  });

  // 2026-08-21 子任务 1:agent_exited 按 resolved 处理 —— agent 进程退出后
  // 挂着的审批卡是 stale(菜单随进程死了,永远等不到 resolved 配对),
  // 直接翻终态清角标;agent_appeared 对卡片流是 no-op。
  it("agent_exited 清掉该 pane 的 waiting 卡片(agent 死了审批卡是 stale)", () => {
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "x",
    });
    const id = firstCard()!.id;
    handleInteractionEvent({
      kind: "agent_exited",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "",
    });
    expect(cardStatus(id)).toBe("resolved");
    expect(isInteractionWaiting("tab-1")).toBe(false);
  });

  it("agent_appeared 是 no-op,不新增消息", () => {
    handleInteractionEvent({
      kind: "agent_appeared",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "",
    });
    expect(useStore.getState().messages).toHaveLength(0);
  });

  // 5. dismissInteraction → 卡片翻 dismissed + 角标清除。
  it("dismissInteraction 翻卡片为 dismissed 并清角标", () => {
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "x",
    });
    const id = firstCard()!.id;
    dismissInteraction(id);
    expect(cardStatus(id)).toBe("dismissed");
    expect(isInteractionWaiting("tab-1")).toBe(false);
  });

  // 6. resolved(未知 tab) → no-op 不新增消息。
  it("resolved(未知 tab) 是 no-op,不新增消息", () => {
    handleInteractionEvent({
      kind: "resolved",
      tab_id: "tab-unknown",
      agent_id: "",
      excerpt: "",
    });
    expect(useStore.getState().messages).toHaveLength(0);
    expect(isInteractionWaiting("tab-unknown")).toBe(false);
  });

  // 角标订阅:waiting/resolved/removeInteractionNotice 都通知订阅者。
  it("subscribeInteractions 在状态变化时通知,removeInteractionNotice 清角标", () => {
    const seen: string[] = [];
    const unsub = subscribeInteractions(() => seen.push("tick"));
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-9",
      agent_id: "kimi-code",
      excerpt: "x",
    });
    expect(seen.length).toBe(1);
    removeInteractionNotice("tab-9");
    expect(isInteractionWaiting("tab-9")).toBe(false);
    expect(seen.length).toBe(2);
    unsub();
    removeInteractionNotice("tab-9"); // 幂等:角标已是 false 时不通知
    expect(seen.length).toBe(2);
  });

  // fix1 (2026-08-16): close tab 的时序 —— removeInteractionNotice 只清
  // 角标、保留 msgId 映射;watcher 迟到的 resolved 事件仍能经 entry 找到
  // 卡片翻 resolved,并把镜像 entry delete 掉。
  it("close tab 后迟到的 resolved 仍能翻卡片终态并清镜像", () => {
    const seen: string[] = [];
    subscribeInteractions(() => seen.push("tick"));
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "x",
    });
    const id = firstCard()!.id;
    // closeTabCore:角标立即清除,但映射保留
    removeInteractionNotice("tab-1");
    expect(isInteractionWaiting("tab-1")).toBe(false);
    expect(cardStatus(id)).toBe("pending"); // 卡片暂未被翻
    // watcher 最长 2s 后 emit resolved
    handleInteractionEvent({
      kind: "resolved",
      tab_id: "tab-1",
      agent_id: "",
      excerpt: "",
    });
    expect(cardStatus(id)).toBe("resolved");
    // 镜像已 delete:再来一次 resolved 是 no-op(不通知订阅者)
    const ticks = seen.length;
    handleInteractionEvent({
      kind: "resolved",
      tab_id: "tab-1",
      agent_id: "",
      excerpt: "",
    });
    expect(seen.length).toBe(ticks);
  });

  // 非 pending 卡片上的按钮是 no-op(重复点击/已落定)。
  it("dismissInteraction 对非 pending 卡片是 no-op", () => {
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "x",
    });
    const id = firstCard()!.id;
    handleInteractionEvent({
      kind: "resolved",
      tab_id: "tab-1",
      agent_id: "",
      excerpt: "",
    });
    dismissInteraction(id); // resolved 卡片:不应被翻回 dismissed
    expect(cardStatus(id)).toBe("resolved");
  });

  // 孤儿对账(2026-08-17 修复):startNewChatSession 清空 messages /
  // capMessages 淘汰最旧消息后,waiting entry 的 msgId 落空 ——
  // 此前 waiting 事件走「entry 已存在」分支,messages.find 落空,
  // 永不补卡,角标永远无卡(事件是转移触发的,不自愈)。
  // 修复:badge=true 的孤儿在 messages 变化时自动补一张新 pending 卡。
  it("messages 被清空后自动补卡;同 tab 新 waiting 更新补发的卡片", () => {
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "first",
    });
    useStore.setState({ messages: [] }); // 模拟 startNewChatSession 清空
    const card = firstCard();
    expect(card?.interactionNotice).toMatchObject({
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "first",
      status: "pending",
    });
    expect(isInteractionWaiting("tab-1")).toBe(true);

    // 下一个 waiting 事件命中补发的卡片(更新 excerpt),不重复发卡
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "second",
    });
    const cards = useStore.getState().messages.filter((m) => m.interactionNotice);
    expect(cards).toHaveLength(1);
    expect(cards[0]!.interactionNotice?.excerpt).toBe("second");
    expect(cards[0]!.interactionNotice?.status).toBe("pending");
  });

  // badge=false(已忽略/已聚焦)的孤儿不补卡,entry 直接清掉;
  // 若 tab 仍在等待,下一个 waiting 事件走「无 entry」分支重新发卡。
  it("已忽略卡片的孤儿 entry 被清掉,下一个 waiting 重新发卡", () => {
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "first",
    });
    dismissInteraction(firstCard()!.id);
    useStore.setState({ messages: [] });
    // 不补卡(用户已忽略),角标保持熄灭
    expect(useStore.getState().messages).toHaveLength(0);
    expect(isInteractionWaiting("tab-1")).toBe(false);

    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "second",
    });
    const cards = useStore.getState().messages.filter((m) => m.interactionNotice);
    expect(cards).toHaveLength(1);
    expect(cards[0]!.interactionNotice?.excerpt).toBe("second");
    expect(cards[0]!.interactionNotice?.status).toBe("pending");
    expect(isInteractionWaiting("tab-1")).toBe(true);
  });

  // round-2 review Important-1:两个 tab 同时孤儿(messages 一次性清空)。
  // 旧实现对账循环带 st 快照迭代,嵌套对账补过的条目会被外层误判仍为
  // 孤儿 → 重复卡 + 野条目。修复:每次对账只补一张卡就返回,嵌套调用
  // 拿最新 state 依次处理其余孤儿。
  it("两个 tab 同时孤儿:重置后各补恰好一张卡,后续 waiting 命中补发卡", () => {
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "first-1",
    });
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-2",
      agent_id: "claude-code",
      excerpt: "first-2",
    });
    useStore.setState({ messages: [] }); // 模拟 startNewChatSession 清空
    const cards = useStore.getState().messages.filter((m) => m.interactionNotice);
    expect(cards).toHaveLength(2);
    expect(cards.map((c) => c.interactionNotice?.tab_id).sort()).toEqual([
      "tab-1",
      "tab-2",
    ]);
    expect(cards.every((c) => c.interactionNotice?.status === "pending")).toBe(
      true,
    );

    // map 跟踪的是补发后存活的 msgId:tab-2 的新 waiting 更新补发卡,
    // 不重复发卡
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-2",
      agent_id: "claude-code",
      excerpt: "second-2",
    });
    const after = useStore.getState().messages.filter((m) => m.interactionNotice);
    expect(after).toHaveLength(2);
    const tab2 = after.find((m) => m.interactionNotice?.tab_id === "tab-2");
    expect(tab2?.interactionNotice?.excerpt).toBe("second-2");
    expect(tab2?.interactionNotice?.status).toBe("pending");
  });

  // round-3 review:混合孤儿 —— 同一次 messages 清空里既有 badge=false
  // (已忽略)又有 badge=true(仍在等待)的 entry。这是三缸对账里唯一的
  // 两臂循环(continue vs return),回归锁:已忽略的清掉不补卡,仍在等待
  // 的补恰好一张卡。故意让 badge=false 的 entry 先插入(Map 按插入序
  // 迭代),覆盖「先 continue 后 return」的顺序。
  it("混合孤儿:已忽略 entry 清除不补卡,等待中 tab 补恰好一张卡", () => {
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-2",
      agent_id: "claude-code",
      excerpt: "will-dismiss",
    });
    dismissInteraction(firstCard()!.id); // tab-2 → badge=false
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "still-waiting",
    });

    useStore.setState({ messages: [] }); // 模拟 startNewChatSession 清空

    const cards = useStore.getState().messages.filter((m) => m.interactionNotice);
    expect(cards).toHaveLength(1);
    expect(cards[0]!.interactionNotice).toMatchObject({
      tab_id: "tab-1",
      excerpt: "still-waiting",
      status: "pending",
    });
    // tab-2:entry 已清、不补卡、角标保持熄灭;仍在等待的话下一个
    // waiting 事件走「无 entry」分支重新发卡。
    expect(isInteractionWaiting("tab-2")).toBe(false);
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-2",
      agent_id: "claude-code",
      excerpt: "second-2",
    });
    const after = useStore.getState().messages.filter((m) => m.interactionNotice);
    expect(after).toHaveLength(2);
    expect(
      after.find((m) => m.interactionNotice?.tab_id === "tab-2")
        ?.interactionNotice?.excerpt,
    ).toBe("second-2");
  });

  // 2026-08-17:卡片可直接回答菜单(chat 里完成 TUI 的一切操作)。
  const OPTS = [
    { key: "1", label: "Approve once" },
    { key: "2", label: "Approve for this session" },
  ];

  it("waiting 携带 options 进卡片;同 tab 内容变化也刷新 options", () => {
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "Run this command?",
      options: OPTS,
    });
    expect(firstCard()?.interactionNotice?.options).toEqual(OPTS);
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "Run this command? (new)",
      options: [{ key: "1", label: "Yes" }],
    });
    const cards = useStore.getState().messages.filter((m) => m.interactionNotice);
    expect(cards).toHaveLength(1);
    expect(cards[0]!.interactionNotice?.options).toEqual([{ key: "1", label: "Yes" }]);
  });

  it("answerInteraction 成功:卡片翻 answered 记录 label,角标清除", async () => {
    vi.spyOn(tauri, "interactionAnswer").mockResolvedValue("Approve once");
    handleLiveInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "Run this command?",
      options: OPTS,
    });
    const card = firstCard()!;
    await answerInteraction(card.id, "1");
    expect(tauri.interactionAnswer).toHaveBeenCalledWith("tab-1", "1");
    expect(cardStatus(card.id)).toBe("answered");
    expect(
      useStore.getState().messages.find((m) => m.id === card.id)?.interactionNotice
        ?.answer_label,
    ).toBe("Approve once");
    expect(isInteractionWaiting("tab-1")).toBe(false);
  });

  it("answerInteraction 失败(Rust 复验拒绝):卡片保持 pending,角标保留", async () => {
    vi.spyOn(tauri, "interactionAnswer").mockRejectedValue(
      new Error("确认菜单已不在画面中(可能已被处理)"),
    );
    handleLiveInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "Run this command?",
      options: OPTS,
    });
    const card = firstCard()!;
    await answerInteraction(card.id, "1");
    expect(cardStatus(card.id)).toBe("pending");
    expect(isInteractionWaiting("tab-1")).toBe(true);
  });

  it("answered 后同 tab 新 waiting:卡片翻回 pending(上一选择未生效/新菜单)", async () => {
    vi.spyOn(tauri, "interactionAnswer").mockResolvedValue("Approve once");
    handleLiveInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "Run this command?",
      options: OPTS,
    });
    const card = firstCard()!;
    await answerInteraction(card.id, "1");
    expect(cardStatus(card.id)).toBe("answered");
    handleInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "Run this command? (another)",
      options: OPTS,
    });
    expect(cardStatus(card.id)).toBe("pending");
    expect(isInteractionWaiting("tab-1")).toBe(true);
  });

  // 最近待决卡查询 / 数字应答入口已删除(生产改用 usePendingDecisions 投影 +
  // MessageDecisionCard 的 answerInteraction;抽屉数字应答另由
  // PendingDecisionsDrawer.test.tsx 覆盖)。这里只保留 pending 卡本身的判定。
  it("answered / dismissed 的卡片不再算 pending", () => {
    handleLiveInteractionEvent({
      kind: "waiting",
      tab_id: "tab-1",
      agent_id: "kimi-code",
      excerpt: "Run this command?",
      options: OPTS,
    });
    expect(cardStatus(firstCard()!.id)).toBe("pending");
    dismissInteraction(firstCard()!.id);
    expect(cardStatus(firstCard()!.id)).toBe("dismissed");
    expect(isInteractionWaiting("tab-1")).toBe(false);
  });
});
