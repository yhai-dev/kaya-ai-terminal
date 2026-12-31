import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, within } from "@testing-library/react";
import { useRef, useState } from "react";
import { PendingDecisionsDrawer } from "../PendingDecisionsDrawer";
import { useStore, type Message } from "../../lib/store";
import { applyInteractionEvent, __resetRunningAgentsForTests } from "../../lib/runningAgents";
import { __seedPeerDeviceForTest } from "../../lib/peerSync";
import { invokeMock, setTestLocale } from "../../test/setup";
import { handleInteractionEvent, __resetInteractionsForTests } from "../../lib/interactionNotices";
import { MessageDecisionCard } from "../MessageDecisionCard";
import { clearAllToasts, subscribeToasts, type Toast } from "../../lib/toast";

function waiting(options = [{ key: "1", label: "Allow" }]) {
  const event = { kind: "waiting" as const, tab_id: "remote:dev:p", agent_id: "kimi-code",
    excerpt: "Run tests?", options };
  applyInteractionEvent(event, { deviceId: "dev", deviceName: "Office Mac" },
    { generation: "g1", waitingToken: "w1", project: "Project A", accessMode: "control" });
  return event;
}
function renderDrawer() {
  return render(<PendingDecisionsDrawer open onClose={vi.fn()} onViewMessage={vi.fn()} />);
}

beforeEach(() => {
  __resetInteractionsForTests();
  __resetRunningAgentsForTests();
  useStore.setState(useStore.getInitialState());
  vi.clearAllMocks();
  clearAllToasts();
  invokeMock.mockResolvedValue("Allowed");
  __seedPeerDeviceForTest({ device_id: "dev", device_name: "Office Mac", online: true,
    protocol_v: 2, incompatible_version: false, last_seen_ms: 1 });
});

describe("PendingDecisionsDrawer", () => {
  it("does not make the app root inert or trap Tab away from the visible topbar", () => {
    const { container } = renderDrawer();
    expect(container.inert).not.toBe(true);
    expect(screen.getByRole("dialog")).not.toHaveAttribute("aria-modal", "true");
    const close = within(screen.getByRole("dialog")).getByRole("button");
    close.focus();
    expect(fireEvent.keyDown(close, { key: "Tab" })).toBe(true);
  });

  it("answers an explicitly focused item by digit, not an input or IME event", async () => {
    waiting();
    renderDrawer();
    const item = screen.getByTestId("pending-waiting-remote:dev:p");
    item.focus();
    fireEvent.keyDown(item, { key: "1", isComposing: true });
    expect(invokeMock).not.toHaveBeenCalledWith("peer_interaction_answer", expect.anything());
    const input = document.createElement("input");
    item.append(input);
    input.focus();
    fireEvent.keyDown(input, { key: "1" });
    expect(invokeMock).not.toHaveBeenCalledWith("peer_interaction_answer", expect.anything());
    input.remove();
    item.focus();
    await act(async () => fireEvent.keyDown(item, { key: "1" }));
    expect(invokeMock).toHaveBeenCalledWith("peer_interaction_answer", {
      deviceId: "dev", paneId: "p", agentId: "kimi-code", generation: "g1", waitingToken: "w1", key: "1",
    });
    expect(screen.getByTestId("pending-device-remote:dev:p")).toHaveTextContent("Office Mac");
    expect(item).toHaveTextContent("Project A");
  });

  it.each(["metaKey", "ctrlKey", "altKey", "shiftKey"])("does not answer a decision with %s + digit", async (modifier) => {
    waiting();
    renderDrawer();
    const item = screen.getByTestId("pending-waiting-remote:dev:p");
    item.focus();
    await act(async () => fireEvent.keyDown(item, { key: "1", [modifier]: true }));
    expect(invokeMock).not.toHaveBeenCalledWith("peer_interaction_answer", expect.anything());
    expect(screen.getByTestId("pending-waiting-remote:dev:p")).toBeInTheDocument();
  });

  it("restores the settings editor focus and removes its keyboard handler on close", () => {
    waiting();
    function Harness() {
      const [open, setOpen] = useState(false);
      const opened = useRef(false);
      return <><input aria-label="Device name" defaultValue="draft" onFocus={() => {
        if (!opened.current) { opened.current = true; setOpen(true); }
      }} />
        <PendingDecisionsDrawer open={open} onClose={() => setOpen(false)} onViewMessage={vi.fn()} /></>;
    }
    render(<Harness />);
    const editor = screen.getByLabelText("Device name");
    act(() => editor.focus());
    fireEvent.keyDown(screen.getByRole("dialog"), { key: "Escape" });
    expect(editor).toHaveFocus();
    expect(editor).toHaveValue("draft");
    fireEvent.keyDown(editor, { key: "1" });
    expect(invokeMock).not.toHaveBeenCalledWith("peer_interaction_answer", expect.anything());
  });

  it("waiting without options is readable but has no fabricated approval", () => {
    waiting([]);
    renderDrawer();
    const item = screen.getByTestId("pending-waiting-remote:dev:p");
    expect(item).toHaveTextContent("Run tests?");
    expect(within(item).queryByRole("button")).toBeNull();
  });

  it("deduplicates a live notice, keeps history, and offers the original message", async () => {
    handleInteractionEvent(waiting());
    const message = useStore.getState().messages[0];
    const view = vi.fn();
    render(<PendingDecisionsDrawer open onClose={vi.fn()} onViewMessage={view} />);
    expect(screen.queryByTestId("pending-waiting-remote:dev:p")).toBeNull();
    const item = screen.getByTestId(`pending-message-${message.id}`);
    fireEvent.click(within(item).getByTestId("pending-view-message"));
    expect(view).toHaveBeenCalledWith(message.id);
    await act(async () => fireEvent.click(within(item).getByRole("button", { name: "1 Allow" })));
    expect(screen.queryByTestId(`pending-message-${message.id}`)).toBeNull();
    expect(screen.queryByTestId("pending-waiting-remote:dev:p")).toBeNull();
    expect(useStore.getState().messages[0].interactionNotice?.status).toBe("answered");
  });

  // 2026-11-16:App 的全局热键早退按 `.pending-drawer-overlay` 判定「抽屉打开」。
  // 这条锁住真实组件对外暴露的 portal 容器 class 与挂载 / 卸载时机(元素本身
  // 不带 inert / hidden / aria-hidden,才不会被 App 的可见性排除掉);组件换
  // 容器或改名时,App 的 selector 会一起失效,这里先红。
  it("renders the .pending-drawer-overlay portal only while open", () => {
    const { rerender } = render(<PendingDecisionsDrawer open={false} onClose={vi.fn()} onViewMessage={vi.fn()} />);
    expect(document.querySelector(".pending-drawer-overlay")).toBeNull();
    rerender(<PendingDecisionsDrawer open onClose={vi.fn()} onViewMessage={vi.fn()} />);
    const overlay = document.querySelector(".pending-drawer-overlay");
    expect(overlay).not.toBeNull();
    expect(overlay!.querySelector('[role="dialog"]')).not.toBeNull();
    expect(overlay).not.toHaveAttribute("inert");
    expect(overlay).not.toHaveAttribute("hidden");
    expect(overlay).not.toHaveAttribute("aria-hidden");
    rerender(<PendingDecisionsDrawer open={false} onClose={vi.fn()} onViewMessage={vi.fn()} />);
    expect(document.querySelector(".pending-drawer-overlay")).toBeNull();
  });

  it("focuses a merged notice by its verified pane and answers only that item", async () => {
    const event = waiting();
    applyInteractionEvent({ ...event, tab_id: "remote:dev:other", excerpt: "Other decision?" },
      { deviceId: "dev", deviceName: "Office Mac" },
      { generation: "g2", waitingToken: "w2", project: "Project B" });
    handleInteractionEvent(event);
    const message = useStore.getState().messages[0];
    const { rerender } = render(<PendingDecisionsDrawer open={false} onClose={vi.fn()} onViewMessage={vi.fn()} />);
    const scrollIntoView = vi.fn();
    const originalScroll = HTMLElement.prototype.scrollIntoView;
    HTMLElement.prototype.scrollIntoView = scrollIntoView;
    try {
      rerender(<PendingDecisionsDrawer open focusPaneId="remote:dev:p" onClose={vi.fn()} onViewMessage={vi.fn()} />);
      const item = screen.getByTestId(`pending-message-${message.id}`);
      expect(screen.getByTestId("pending-waiting-remote:dev:other")).toBeInTheDocument();
      expect(item).toHaveFocus();
      expect(scrollIntoView).toHaveBeenCalledWith({ block: "nearest" });
      expect(scrollIntoView.mock.contexts).toEqual([item]);
      await act(async () => fireEvent.keyDown(item, { key: "1" }));
      expect(invokeMock.mock.calls.filter(([name]) => name === "peer_interaction_answer")).toEqual([
        ["peer_interaction_answer", {
          deviceId: "dev", paneId: "p", agentId: "kimi-code", generation: "g1", waitingToken: "w1", key: "1",
        }],
      ]);
      expect(screen.getByTestId("pending-waiting-remote:dev:other")).toBeInTheDocument();
    } finally {
      HTMLElement.prototype.scrollIntoView = originalScroll;
    }
  });

  it("renders remote grant details with device origin and never shows remember-device checkbox", () => {
    const message: Message = { id: "grant", role: "assistant", content: "", createdAt: 1,
      grantRequest: { tab_id: "remote:dev:p", tab_label: "Kimi #1", agent_id: "kimi-code", pid: 1,
        status: "pending", grant_id: "g", preview: "run tests",
        origin: { direction: "incoming", deviceId: "dev" } } };
    useStore.setState({ messages: [message] });
    renderDrawer();
    expect(screen.getByTestId("grant-card-origin")).toHaveTextContent("Office Mac");
    expect(screen.getByTestId("grant-card-preview")).toHaveTextContent("run tests");
    expect(screen.queryByTestId("grant-remember")).toBeNull();
  });

  it("submits remote grant decision once across history and drawer without rememberScope", async () => {
    const message: Message = { id: "grant", role: "assistant", content: "", createdAt: 1,
      grantRequest: { tab_id: "p", tab_label: "Kimi #1", agent_id: "kimi-code", pid: 0,
        status: "pending", grant_id: "g", preview: "run tests", generation: "g1",
        device_id: "dev", origin: { direction: "incoming", deviceId: "dev" } } };
    useStore.setState({ messages: [message] });
    let finish!: () => void;
    invokeMock.mockImplementation((command) => command === "peer_grant_respond"
      ? new Promise<void>((resolve) => { finish = resolve; }) : Promise.resolve());
    render(<><MessageDecisionCard message={message} />
      <PendingDecisionsDrawer open onClose={vi.fn()} onViewMessage={vi.fn()} /></>);
    const item = screen.getByTestId("pending-message-grant");
    expect(within(item).queryByTestId("grant-remember")).toBeNull();
    await act(async () => {
      fireEvent.click(within(item).getByTestId("grant-allow"));
      fireEvent.click(screen.getAllByTestId("grant-allow")[0]);
    });
    expect(invokeMock.mock.calls.filter(([name]) => name === "peer_grant_respond")).toEqual([
      ["peer_grant_respond", {
        deviceId: "dev", grantId: "g", paneId: "p", agentId: "kimi-code", generation: "g1", approved: true,
      }],
    ]);
    await act(async () => finish());
    expect(useStore.getState().messages[0].grantRequest?.status).toBe("granted");
    expect(screen.queryByTestId("pending-message-grant")).toBeNull();
  });

  it("keeps a failed grant pending and shows localized error without raw prefix", async () => {
    const message: Message = { id: "grant", role: "assistant", content: "", createdAt: 1,
      grantRequest: { tab_id: "p", tab_label: "Kimi #1", agent_id: "kimi-code", pid: 0,
        status: "pending", grant_id: "g", generation: "g1",
        device_id: "dev", origin: { direction: "incoming", deviceId: "dev" } } };
    useStore.setState({ messages: [message] });
    invokeMock.mockRejectedValue(new Error("entitlement: peer_control_requires_paid"));
    let notices: Toast[] = [];
    const unsubscribe = subscribeToasts((next) => { notices = next; });
    renderDrawer();
    await act(async () => fireEvent.click(screen.getByTestId("grant-allow")));
    expect(useStore.getState().messages[0].grantRequest?.status).toBe("pending");
    expect(screen.getByTestId("grant-allow")).toBeEnabled();
    expect(notices).toHaveLength(1);
    expect(notices[0]!.kind).toBe("error");
    expect(notices[0]!.text).not.toContain("entitlement:");
    unsubscribe();
  });

  it("offline remote waiting remains read-only with unavailable reason", () => {
    waiting();
    __seedPeerDeviceForTest({ device_id: "dev", device_name: "Office Mac", online: false,
      protocol_v: 2, incompatible_version: false, last_seen_ms: 1 });
    renderDrawer();
    const item = screen.getByTestId("pending-waiting-remote:dev:p");
    expect(item).toHaveTextContent("Run tests?");
    expect(screen.getByTestId("pending-unavailable-remote:dev:p")).toHaveTextContent(/离线/);
    expect(within(item).queryByRole("button")).toBeNull();
    fireEvent.keyDown(item, { key: "1" });
    expect(invokeMock).not.toHaveBeenCalledWith("peer_interaction_answer", expect.anything());
  });

  it("reports a replaced local session instead of dropping the answer silently", async () => {
    setTestLocale("en");
    const tab = { id: "tab", activePaneId: "p", layout: { kind: "leaf" as const, paneId: "p" }, createdAt: 1,
      panes: { p: { id: "p", sessionId: "s1", title: "shell", cwd: "/tmp", status: "alive" as const,
        hasForeground: true, createdAt: 1 } } };
    useStore.getState().setTerminalTabs([tab]);
    applyInteractionEvent({ kind: "waiting" as const, tab_id: "p", agent_id: "kimi-code",
      excerpt: "Run tests?", options: [{ key: "1", label: "Allow" }] });
    renderDrawer();
    const oldButton = screen.getByRole("button", { name: "1 Allow" });
    act(() => useStore.getState().setTerminalTabs([{ ...tab, panes: { p: { ...tab.panes.p, sessionId: "s2" } } }]));
    await act(async () => fireEvent.click(oldButton));
    expect(invokeMock).not.toHaveBeenCalledWith("interaction_answer", expect.anything());
    expect(screen.getByRole("alert")).toHaveTextContent("This confirmation changed");
    setTestLocale("zh-CN");
  });

  it("binds the session a local pane receives after the first frame", async () => {
    const tab = { id: "tab", activePaneId: "p", layout: { kind: "leaf" as const, paneId: "p" }, createdAt: 1,
      panes: { p: { id: "p", sessionId: "", title: "shell", cwd: "/tmp", status: "pending" as const,
        hasForeground: false, createdAt: 1 } } };
    useStore.getState().setTerminalTabs([tab]);
    applyInteractionEvent({ kind: "waiting" as const, tab_id: "p", agent_id: "kimi-code",
      excerpt: "Run tests?", options: [{ key: "1", label: "Allow" }] });
    renderDrawer();
    act(() => useStore.getState().setTerminalTabs([{ ...tab, panes: { p: { ...tab.panes.p,
      sessionId: "s1", status: "alive", hasForeground: true } } }]));
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "1 Allow" })));
    expect(invokeMock).toHaveBeenCalledWith("interaction_answer", { tabId: "p", key: "1" });
  });

  it("binds each local waiting occurrence to its own session without remounting the drawer", async () => {
    const tab = { id: "tab", activePaneId: "p", layout: { kind: "leaf" as const, paneId: "p" }, createdAt: 1,
      panes: { p: { id: "p", sessionId: "s1", title: "shell", cwd: "/tmp", status: "alive" as const,
        hasForeground: true, createdAt: 1 } } };
    useStore.getState().setTerminalTabs([tab]);
    const event = { kind: "waiting" as const, tab_id: "p", agent_id: "kimi-code",
      excerpt: "Run tests?", options: [{ key: "1", label: "Allow" }] };
    applyInteractionEvent(event);
    useStore.setState({ llmStreaming: true });
    renderDrawer();
    const oldButton = screen.getByRole("button", { name: "1 Allow" });
    act(() => useStore.getState().setTerminalTabs([{ ...tab, panes: { p: { ...tab.panes.p, sessionId: "s2" } } }]));
    await act(async () => fireEvent.click(oldButton));
    expect(invokeMock).not.toHaveBeenCalledWith("interaction_answer", expect.anything());
    act(() => applyInteractionEvent(event));
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "1 Allow" })));
    expect(invokeMock).toHaveBeenCalledWith("interaction_answer", { tabId: "p", key: "1" });
  });

  it("等待决策项上下文展示所属项目名与任务备注", () => {
    useStore.getState().addWorkspaceProject({
      name: "卡亚",
      kind: "git",
      repoKey: "github.com/yunhou/kaya",
      repoUrl: "https://github.com/yunhou/kaya",
    });
    applyInteractionEvent(
      {
        kind: "waiting",
        tab_id: "remote:dev:p-proj",
        agent_id: "claude-code",
        excerpt: "Approve deploy?",
        options: [{ key: "1", label: "Allow" }],
      },
      { deviceId: "dev", deviceName: "Office Mac" },
      {
        generation: "g2",
        waitingToken: "w2",
        cwd: "/Users/bob/kaya-branch",
        project: "重构侧栏",
        repoKey: "github.com/yunhou/kaya",
      },
    );
    renderDrawer();
    const item = screen.getByTestId("pending-waiting-remote:dev:p-proj");
    expect(item).toHaveTextContent("卡亚 · 重构侧栏");
  });
});
