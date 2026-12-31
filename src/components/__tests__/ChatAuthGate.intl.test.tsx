// intl region 分支:ChatAuthGate 在 REGION="intl" 时同时提供 Google 与 GitHub 登录
// (locked / pending / offlineRetrying 三态均渲染双按钮，分别调 authStartGoogle / authStartGithub)。
import { describe, it, expect, beforeEach, vi } from "vitest";
import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { ChatAuthGate } from "../ChatAuthGate";
import { useAuth } from "../../lib/auth";

vi.mock("../../lib/tauri", () => ({
  authStartWechat: vi.fn(),
  authStartGithub: vi.fn(),
  authStartGoogle: vi.fn(),
  authOpenPricing: vi.fn(),
  authOpenConsole: vi.fn(),
  REGION: "intl",
}));
vi.mock("../../lib/toast", () => ({
  showToast: vi.fn(),
}));
import { authStartGithub, authStartGoogle, authStartWechat } from "../../lib/tauri";
import { showToast } from "../../lib/toast";

const child = <div data-testid="chat-child" />;

describe("ChatAuthGate — intl region (Google + GitHub login)", () => {
  beforeEach(() => {
    useAuth.setState({
      snapshot: null,
      loading: false,
      settled: true,
      offlineRetrying: false,
      lastFetchedAt: null,
      lastOAuthProvider: null,
    });
    vi.mocked(authStartGoogle).mockReset();
    vi.mocked(authStartGithub).mockReset();
    vi.mocked(authStartWechat).mockReset();
    vi.mocked(showToast).mockReset();
  });

  it("intl locked 未登录 → 同时渲染等权「Google 登录」与「GitHub 登录」图标按钮并记录 lastOAuthProvider", async () => {
    vi.mocked(authStartGoogle).mockResolvedValue(undefined as never);
    vi.mocked(authStartGithub).mockResolvedValue(undefined as never);
    render(<ChatAuthGate>{child}</ChatAuthGate>);
    const googleBtn = screen.getByTestId("chat-auth-gate-login-google");
    const githubBtn = screen.getByTestId("chat-auth-gate-login-github");
    expect(googleBtn).toHaveTextContent("Google 登录");
    expect(githubBtn).toHaveTextContent("GitHub 登录");
    expect(googleBtn).toHaveClass("oauth-login-btn");
    expect(githubBtn).toHaveClass("oauth-login-btn");
    expect(googleBtn.querySelector("svg")).not.toBeNull();
    expect(githubBtn.querySelector("svg")).not.toBeNull();

    await userEvent.click(googleBtn);
    expect(authStartGoogle).toHaveBeenCalledTimes(1);
    expect(useAuth.getState().lastOAuthProvider).toBe("google");
    expect(authStartWechat).not.toHaveBeenCalled();

    await userEvent.click(githubBtn);
    expect(authStartGithub).toHaveBeenCalledTimes(1);
    expect(useAuth.getState().lastOAuthProvider).toBe("github");
    expect(authStartWechat).not.toHaveBeenCalled();
  });

  it("intl pending 占位 → 同时渲染带图标的 Google / GitHub 登录按钮", async () => {
    vi.mocked(authStartGoogle).mockResolvedValue(undefined as never);
    vi.mocked(authStartGithub).mockResolvedValue(undefined as never);
    useAuth.setState({ settled: false, offlineRetrying: false });
    render(<ChatAuthGate>{child}</ChatAuthGate>);

    const googleBtn = screen.getByTestId("chat-auth-gate-pending-google");
    const githubBtn = screen.getByTestId("chat-auth-gate-pending-github");
    expect(googleBtn).toHaveClass("oauth-login-btn");
    expect(githubBtn).toHaveClass("oauth-login-btn");
    expect(googleBtn.querySelector("svg")).not.toBeNull();
    expect(githubBtn.querySelector("svg")).not.toBeNull();

    await userEvent.click(googleBtn);
    expect(useAuth.getState().lastOAuthProvider).toBe("google");
    await userEvent.click(githubBtn);
    expect(useAuth.getState().lastOAuthProvider).toBe("github");
    expect(authStartGoogle).toHaveBeenCalledTimes(1);
    expect(authStartGithub).toHaveBeenCalledTimes(1);
    expect(authStartWechat).not.toHaveBeenCalled();
  });

  it("intl offlineRetrying 占位 → 同时渲染 compact 版 Google / GitHub 登录按钮", async () => {
    vi.mocked(authStartGoogle).mockResolvedValue(undefined as never);
    vi.mocked(authStartGithub).mockResolvedValue(undefined as never);
    useAuth.setState({ settled: false, offlineRetrying: true });
    render(<ChatAuthGate>{child}</ChatAuthGate>);

    const googleBtn = screen.getByTestId("chat-auth-gate-offline-login-google");
    const githubBtn = screen.getByTestId("chat-auth-gate-offline-login-github");
    expect(googleBtn).toHaveClass("oauth-login-btn", "oauth-login-btn--compact");
    expect(githubBtn).toHaveClass("oauth-login-btn", "oauth-login-btn--compact");

    await userEvent.click(googleBtn);
    await userEvent.click(githubBtn);
    expect(authStartGoogle).toHaveBeenCalledTimes(1);
    expect(authStartGithub).toHaveBeenCalledTimes(1);
    expect(authStartWechat).not.toHaveBeenCalled();
  });

  it("authStartGoogle / authStartGithub reject 时回滚 lastOAuthProvider 并提示 toast", async () => {
    vi.mocked(authStartGoogle).mockRejectedValueOnce(new Error("open_url: blocked"));
    render(<ChatAuthGate>{child}</ChatAuthGate>);

    await userEvent.click(screen.getByTestId("chat-auth-gate-login-google"));
    expect(useAuth.getState().lastOAuthProvider).toBeNull();
    expect(showToast).toHaveBeenCalledWith("error", expect.any(String));

    useAuth.setState({ lastOAuthProvider: "google" });
    vi.mocked(authStartGithub).mockRejectedValueOnce(new Error("open_url: blocked"));
    await userEvent.click(screen.getByTestId("chat-auth-gate-login-github"));
    expect(useAuth.getState().lastOAuthProvider).toBe("google");
    expect(showToast).toHaveBeenCalledTimes(2);
  });

  it("在途发起登录期间禁用双按钮，防止并发交替 click 交错回滚", async () => {
    let resolvePending!: () => void;
    vi.mocked(authStartGoogle).mockImplementationOnce(
      () => new Promise<void>((resolve) => { resolvePending = resolve; }) as never
    );
    render(<ChatAuthGate>{child}</ChatAuthGate>);
    const googleBtn = screen.getByTestId("chat-auth-gate-login-google");
    const githubBtn = screen.getByTestId("chat-auth-gate-login-github");

    await userEvent.click(googleBtn);
    expect(googleBtn).toBeDisabled();
    expect(githubBtn).toBeDisabled();
    await userEvent.click(githubBtn);
    expect(authStartGithub).not.toHaveBeenCalled();

    resolvePending();
    await vi.waitFor(() => expect(googleBtn).not.toBeDisabled());
    expect(githubBtn).not.toBeDisabled();
  });
});
