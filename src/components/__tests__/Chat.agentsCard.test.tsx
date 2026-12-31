// Chat — /agents 卡片绑定/解除回归(2026-08-18 Round4 清理):
// Round3 起绑定/解除只写 live agentTarget(store 顶层字段),卡片头部由
// AgentsCard 的 narrow selector 订阅驱动,不再 updateMessage 回写 ——
// messagesRenderablyEqual / messageItemAreEqual 的 agentsNotice 比较是
// 防御性不变量:若未来恢复 message 级回写路径,缺比较将重演 R1 的
// memo 吞回写 bug(绑定/解除只改 m.agentsNotice 时 Chat 判等价不重渲
// 染,MessageItem 拿不到新 props,「当前目标/解除」行的出现与消失被
// memo 静默吞掉)。比较项回归锁在 Chat.render-isolation.test.tsx。
// 本文件走真实父级更新路径:真实 Chat + 真实 MessageItem + 真实
// chatCommands,不手动 rerender 喂新 props;mock 只留最小集
// (照 Chat.handleSend.test.tsx 的模式)。

import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { render, fireEvent, act, screen } from "@testing-library/react";
import { Chat } from "../Chat";
import { useStore } from "../../lib/store";
import * as tauri from "../../lib/tauri";

// Composer 简化:只暴露 onSend 给测试(globalThis 存 props)。
const ComposerMock = vi.fn((props: { onSend: (t: string) => void }) => {
  (globalThis as { __composerProps?: unknown }).__composerProps = props;
  return null;
});
vi.mock("../Composer", () => ({
  Composer: (props: unknown) => ComposerMock(props as never),
}));
vi.mock("../ChatAuthGate", () => ({
  ChatAuthGate: ({ children }: { children: React.ReactNode }) => children,
  useChatAccessLocked: () => false,
}));
// llm 层不经过(/agents 在 tryChatCommand 就短路),mock 掉避免拖入流式依赖。
vi.mock("../../lib/llm", () => ({
  runAgent: vi.fn(),
  stopAgent: vi.fn(),
  isLocalBaseUrl: () => false,
}));

// 单 pane tab 构造器(照 chatCommands.test.ts 的 tabWithPane 最小集),
// 让 paneLabel("p1") 解析出标题。
function tabWithPane(tabId: string, paneId: string, title: string) {
  return {
    id: tabId,
    layout: { kind: "leaf" as const, paneId },
    panes: {
      [paneId]: {
        id: paneId,
        sessionId: "",
        title,
        cwd: "~",
        hasForeground: false,
        status: "alive" as const,
        createdAt: 1,
      },
    },
    activePaneId: paneId,
    createdAt: 1,
  };
}

function composerProps() {
  return (globalThis as {
    __composerProps?: { onSend: (t: string) => void };
  }).__composerProps!;
}

beforeEach(() => {
  ComposerMock.mockClear();
  useStore.setState(useStore.getInitialState());
  useStore.setState({ messages: [] });
  // jsdom 无 scrollTo(照 Chat.handleSend.test.tsx 的桩)
  if (typeof HTMLElement !== "undefined" && !HTMLElement.prototype.scrollTo) {
    HTMLElement.prototype.scrollTo = function () {};
  }
});
afterEach(() => vi.restoreAllMocks());

describe("Chat — /agents 卡片绑定/解除(live 订阅驱动;agentsNotice 比较为防御性不变量)", () => {
  it("点击绑定 → 「当前目标/解除」行即时出现;解除 → 消失", async () => {
    vi.spyOn(tauri, "codingTargets").mockResolvedValue([
      { tab_id: "p1", agent_id: "kimi-code", display_name: "Kimi Code", waiting: false },
    ]);
    useStore.setState({
      terminal: { tabs: [tabWithPane("t1", "p1", "kimi pane")], activeTabId: "t1" },
    });

    render(<Chat />);

    // 1. 经 Composer mock 的 onSend 发 /agents(act 包裹,等卡片入 store)
    await act(async () => {
      composerProps().onSend("/agents");
    });
    // 2. 卡片出现
    expect(await screen.findByTestId("agents-card")).toBeTruthy();
    expect(screen.queryByTestId("agents-unbind")).toBeNull();

    // 3. 点绑定 —— 真实 bindAgentTargetFromCard 只写 live agentTarget,
    //    不回写卡片:「解除」行由 AgentsCard 头部 narrow selector 订阅
    //    驱动即时出现。agentsNotice 比较是防御性不变量,回归锁在
    //    Chat.render-isolation.test.tsx,不在这里重复判定。
    act(() => {
      fireEvent.click(screen.getByTestId("agents-bind-p1"));
    });
    expect(await screen.findByTestId("agents-unbind")).toBeTruthy();
    expect(useStore.getState().agentTarget?.tabId).toBe("p1");

    // 4. 点解除 —— 「当前目标/解除」行消失,bind 按钮仍在
    act(() => {
      fireEvent.click(screen.getByTestId("agents-unbind"));
    });
    await screen.findByTestId("agents-bind-p1");
    expect(screen.queryByTestId("agents-unbind")).toBeNull();
    expect(useStore.getState().agentTarget).toBeNull();
  });

  it("Round2 M-1:stale 清绑定(setAgentTarget(null),不碰卡片)后头部解除按钮即时消失", async () => {
    vi.spyOn(tauri, "codingTargets").mockResolvedValue([
      { tab_id: "p1", agent_id: "kimi-code", display_name: "Kimi Code", waiting: false },
    ]);
    useStore.setState({
      terminal: { tabs: [tabWithPane("t1", "p1", "kimi pane")], activeTabId: "t1" },
    });

    render(<Chat />);

    await act(async () => {
      composerProps().onSend("/agents");
    });
    expect(await screen.findByTestId("agents-card")).toBeTruthy();

    act(() => {
      fireEvent.click(screen.getByTestId("agents-bind-p1"));
    });
    expect(await screen.findByTestId("agents-unbind")).toBeTruthy();

    // 模拟转发侧 fail-closed 错误后的 stale 清除:只动 live agentTarget,
    // 不 updateMessage(卡片自身已无绑定快照 —— Round3 删除 boundTabId,
    // 绑定/解除本就不回写卡片)。头部若还读卡片快照就会继续显示
    // 「已绑定 + 解除」—— 回归点(M-1)。
    act(() => {
      useStore.setState({ agentTarget: null });
    });
    expect(screen.queryByTestId("agents-unbind")).toBeNull();
    // 卡片本体与列表项仍在,只有头部消失
    expect(screen.getByTestId("agents-card")).toBeTruthy();
    expect(screen.getByTestId("agents-bind-p1")).toBeTruthy();
  });

  it("bind → unbind → rebind:解除按钮随 live 绑定态显隐,最终绑定态正确", async () => {
    vi.spyOn(tauri, "codingTargets").mockResolvedValue([
      { tab_id: "p1", agent_id: "kimi-code", display_name: "Kimi Code", waiting: false },
    ]);
    useStore.setState({
      terminal: { tabs: [tabWithPane("t1", "p1", "kimi pane")], activeTabId: "t1" },
    });

    render(<Chat />);

    await act(async () => {
      composerProps().onSend("/agents");
    });
    expect(await screen.findByTestId("agents-card")).toBeTruthy();

    // 1. 绑定
    act(() => {
      fireEvent.click(screen.getByTestId("agents-bind-p1"));
    });
    expect(await screen.findByTestId("agents-unbind")).toBeTruthy();
    expect(useStore.getState().agentTarget?.tabId).toBe("p1");

    // 2. 解除
    act(() => {
      fireEvent.click(screen.getByTestId("agents-unbind"));
    });
    await screen.findByTestId("agents-bind-p1");
    expect(screen.queryByTestId("agents-unbind")).toBeNull();
    expect(useStore.getState().agentTarget).toBeNull();

    // 3. 重新绑定 —— 与首次绑定同一代码路径(真实 bindAgentTargetFromCard
    //    只写 live agentTarget),解除按钮随 live 态回归,最终绑定态正确。
    act(() => {
      fireEvent.click(screen.getByTestId("agents-bind-p1"));
    });
    expect(await screen.findByTestId("agents-unbind")).toBeTruthy();
    expect(useStore.getState().agentTarget?.tabId).toBe("p1");
    expect(useStore.getState().agentTarget?.displayName).toBe("Kimi Code");
  });
});
