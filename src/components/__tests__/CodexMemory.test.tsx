import { beforeEach, afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { invokeMock, setTestLocale } from "../../test/setup";
import { useStore } from "../../lib/store";
import { CodexMemory } from "../CodexMemory";

const online = {
  cleanup_pending: false,
  read_error: null,
  live: { ready: true, consolidated_threads: 5, summary: "Shared local memory <img src='invalid'>" },
};
const empty = { ...online, live: null };

describe("Codex 共享记忆", () => {
  beforeEach(() => {
    useStore.setState({ currentConversationId: "conversation-a", });
    invokeMock.mockReset();
  });
  afterEach(() => {
    cleanup();
    setTestLocale("zh-CN");
    vi.restoreAllMocks();
    useStore.setState({ currentConversationId: "", });
  });

  it.each([false, true])("始终自动记忆覆盖桌面、授权 IM 和本机 CLI 的记忆（偏好页=%s）", async (preferencesOnly) => {
    invokeMock.mockResolvedValue(online);
    render(<CodexMemory preferencesOnly={preferencesOnly} />);
    await screen.findByTestId("codex-memory-clear");
    expect(screen.queryByRole("checkbox")).toBeNull();
    expect(screen.queryByRole("button", { name: /管理 IM/ })).toBeNull();
    expect(screen.getByText(/已授权的 IM 用户.*本机 kaya-cli/)).toBeTruthy();
    expect(screen.getByText(/模型供应商.*共享摘要.*IM 回复/)).toBeTruthy();
    const contribution = screen.getByText(/桌面持久对话成功后.*分批尝试归档/);
    expect(contribution).toHaveTextContent(/结果不明.*不自动重发.*可能未归档/);
    expect(contribution).toHaveTextContent(/模型用量.*Codex.*决定/);
    expect(screen.getByText(/浏览器.*镜像.*不会自动/)).toBeTruthy();
    expect(invokeMock.mock.calls).toEqual([
      ["codex_shared_memory", { includeSummary: !preferencesOnly }],
    ]);
  });

  it("英文偏好和清空确认都说明共享范围", async () => {
    setTestLocale("en");
    invokeMock.mockResolvedValue(online);
    render(<CodexMemory preferencesOnly />);
    await screen.findByTestId("codex-memory-clear");
    expect(screen.queryByRole("checkbox")).toBeNull();
    expect(screen.getByText(/authorized IM users.*local kaya-cli/i)).toBeTruthy();
    expect(screen.getByText(/providers.*summary.*IM replies/i)).toBeTruthy();
    const contribution = screen.getByText(/successful persistent desktop chat.*tries to archive.*in batches/i);
    expect(contribution).toHaveTextContent(/unconfirmed.*not automatically retried.*may not be archived/i);
    expect(contribution).toHaveTextContent(/counts toward usage.*Codex decides/i);
    expect(screen.getByText(/browser.*mirror.*automatically/i)).toBeTruthy();
    fireEvent.click(screen.getByTestId("codex-memory-clear"));
    expect(screen.getByRole("group")).toHaveTextContent(/all projects and accounts.*authorized IM users.*local kaya-cli/i);
    expect(invokeMock).toHaveBeenCalledTimes(1);
  });

  it("工具页纯文本渲染原生摘要，偏好页不读取摘要", async () => {
    invokeMock.mockResolvedValue(online);
    const view = render(<CodexMemory />);
    expect(await screen.findByText(online.live.summary)).toBeTruthy();
    expect(screen.getByRole("status").textContent).toContain("5");
    expect(screen.getByRole("status")).toHaveAttribute("data-has-thread", "true");
    expect(view.container.querySelector("img")).toBeNull();
    view.unmount();
    render(<CodexMemory preferencesOnly />);
    await screen.findByTestId("codex-memory-clear");
    expect(screen.getByRole("status")).toHaveAttribute("data-has-thread", "false");
    expect(screen.queryByText(online.live.summary)).toBeNull();
    expect(invokeMock.mock.calls.map(([cmd, args]) => [cmd, args])).toEqual([
      ["codex_shared_memory", {includeSummary:true}],
      ["codex_shared_memory", {includeSummary:false}],
    ]);
  });

  it("平台不支持系统 Codex 时说明限制，不提供操作", async () => {
    invokeMock.mockRejectedValueOnce("codex_runtime:platform_unsupported");
    render(<CodexMemory preferencesOnly />);
    expect(await screen.findByRole("alert")).toHaveTextContent("Apple Silicon");
    expect(screen.queryByRole("checkbox")).toBeNull();
    expect(screen.queryByTestId("codex-memory-clear")).toBeNull();
  });

  it("刷新等待期间撤下旧摘要，失败时不回显底层错误", async () => {
    let reject!: (error: unknown) => void;
    invokeMock.mockResolvedValueOnce(online)
      .mockImplementationOnce(() => new Promise((_, fail) => { reject = fail; }));
    render(<CodexMemory />);
    await screen.findByText(online.live.summary);
    fireEvent.click(screen.getByTestId("codex-memory-refresh"));
    expect(screen.queryByTestId("codex-memory-summary")).toBeNull();
    reject("private error from service");
    expect(await screen.findByRole("alert")).not.toHaveTextContent("private error");
    expect(screen.queryByTestId("codex-memory-summary")).toBeNull();
    expect(screen.queryByRole("checkbox")).toBeNull();
  });

  it("始终开启，清空后可继续积累，旧摘要从界面移除", async () => {
    invokeMock.mockResolvedValueOnce(online).mockResolvedValueOnce(undefined)
      .mockResolvedValueOnce({ ...online, live: null });
    render(<CodexMemory />);
    await screen.findByText(online.live.summary);
    expect(screen.getByText(/自动记忆始终开启/)).toBeTruthy();
    expect(screen.queryByTestId("codex-memory-stop")).toBeNull();
    fireEvent.click(screen.getByTestId("codex-memory-clear"));
    expect(screen.getByRole("group")).toHaveTextContent("清空后将从新对话开始积累记忆");
    fireEvent.click(screen.getByTestId("codex-memory-confirm"));
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("codex_clear_shared_memory", undefined));
    expect(screen.queryByText(online.live.summary)).toBeNull();
    expect(screen.queryByRole("checkbox")).toBeNull();
  });

  it("清空前明确影响所有项目，取消不提交，失败可重试", async () => {
    invokeMock.mockResolvedValueOnce(online).mockRejectedValueOnce("scope_clear_incomplete")
      .mockResolvedValueOnce({ ...empty, cleanup_pending: true });
    render(<CodexMemory />);
    fireEvent.click(await screen.findByText("清空共享记忆…"));
    expect(screen.getByRole("group")).toHaveTextContent(/所有项目和账号.*已授权的 IM 用户.*本机 kaya-cli/);
    fireEvent.click(screen.getByText("取消"));
    expect(invokeMock).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByText("清空共享记忆…"));
    fireEvent.click(screen.getByText("确认清空共享记忆"));
    expect(await screen.findByRole("alert")).toHaveTextContent("清理尚未完成");
    expect(invokeMock).toHaveBeenCalledWith("codex_clear_shared_memory", undefined);
    expect(screen.queryByText(online.live.summary)).toBeNull();
    fireEvent.click(screen.getByText("刷新"));
    expect(await screen.findByText("重试清理…")).toBeTruthy();
  });
});
