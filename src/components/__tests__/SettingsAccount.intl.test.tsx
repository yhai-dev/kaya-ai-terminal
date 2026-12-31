// intl region 分支:SettingsAccount 未登录视图同时显示 Google 与 GitHub 登录按钮，
// 分别调 authStartGoogle / authStartGithub(不调 authStartWechat)；已登录视图
// 按 snapshot.provider 显示 Google / GitHub。
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, cleanup } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { SettingsAccount } from "../SettingsAccount";
import { useAuth, type EntitlementSnapshot } from "../../lib/auth";

vi.mock("../../lib/tauri", () => ({
  authStartWechat: vi.fn(),
  authStartGithub: vi.fn(),
  authStartGoogle: vi.fn(),
  authOpenPricing: vi.fn(),
  authOpenConsole: vi.fn(),
  authLogout: vi.fn(),
  authCompleteCallback: vi.fn(),
  STAGING: false,
  REGION: "intl",
}));
vi.mock("../../lib/toast", () => ({
  showToast: vi.fn(),
}));
vi.mock("../../lib/confirmDialog", () => ({
  askConfirm: vi.fn().mockResolvedValue(true),
}));
vi.mock("../../lib/store", () => ({
  useStore: <T,>(selector: (s: unknown) => T): T => selector({}),
}));
import {
  authStartGithub,
  authStartGoogle,
  authStartWechat,
  authCompleteCallback,
} from "../../lib/tauri";
import { showToast } from "../../lib/toast";

function makeIntlSnapshot(provider: "google" | "github"): EntitlementSnapshot {
  return {
    user_id: "usr_intl",
    provider,
    nickname: "Alice",
    email: "alice@example.com",
    plan: "trial",
    status: "active",
    has_access: true,
    trial_started_at: "2026-12-01T00:00:00Z",
    trial_expires_at: new Date(Date.now() + 86400000 * 5).toISOString(),
    subscription_expires_at: null,
    verified_at: new Date().toISOString(),
  };
}

describe("SettingsAccount — intl region (Google + GitHub login)", () => {
  beforeEach(() => {
    cleanup();
    useAuth.setState({
      snapshot: null,
      loading: false,
      settled: true,
      lastFetchedAt: null,
      requestSettingsOpen: false,
      lastOAuthProvider: null,
    });
    vi.mocked(authStartGoogle).mockReset();
    vi.mocked(authStartGithub).mockReset();
    vi.mocked(authStartWechat).mockReset();
    vi.mocked(authCompleteCallback).mockReset();
    vi.mocked(showToast).mockReset();
  });

  afterEach(() => {
    cleanup();
    useAuth.setState({
      snapshot: null,
      lastFetchedAt: null,
      lastOAuthProvider: null,
    });
  });

  it("未登录视图:同时显示等权「Google 登录」与「GitHub 登录」按钮及图标 + provider 提示走 intl", () => {
    render(<SettingsAccount />);
    const googleBtn = screen.getByTestId("account-login-google");
    const githubBtn = screen.getByTestId("account-login-github");
    expect(googleBtn).toHaveTextContent("Google 登录");
    expect(githubBtn).toHaveTextContent("GitHub 登录");
    expect(googleBtn).toHaveClass("oauth-login-btn");
    expect(githubBtn).toHaveClass("oauth-login-btn");
    expect(googleBtn).not.toHaveClass("primary-btn");
    expect(googleBtn.querySelector("svg")).not.toBeNull();
    expect(githubBtn.querySelector("svg")).not.toBeNull();
    expect(screen.queryByTestId("account-login-wechat")).toBeNull();
    expect(screen.getByText("登录入口由 yhai.dev 提供")).toBeInTheDocument();
  });

  it("点击 Google 登录 → 调 authStartGoogle,不调 authStartGithub/Wechat", async () => {
    vi.mocked(authStartGoogle).mockResolvedValue(undefined as never);
    const user = userEvent.setup();
    render(<SettingsAccount />);
    await user.click(screen.getByTestId("account-login-google"));
    expect(authStartGoogle).toHaveBeenCalledTimes(1);
    expect(authStartGithub).not.toHaveBeenCalled();
    expect(authStartWechat).not.toHaveBeenCalled();
  });

  it("点击 GitHub 登录 → 调 authStartGithub,不调 authStartGoogle/Wechat", async () => {
    vi.mocked(authStartGithub).mockResolvedValue(undefined as never);
    const user = userEvent.setup();
    render(<SettingsAccount />);
    await user.click(screen.getByTestId("account-login-github"));
    expect(authStartGithub).toHaveBeenCalledTimes(1);
    expect(authStartGoogle).not.toHaveBeenCalled();
    expect(authStartWechat).not.toHaveBeenCalled();
  });

  it("已登录视图:按 snapshot.provider 展示 Google 或 GitHub", () => {
    useAuth.setState({ snapshot: makeIntlSnapshot("google"), lastFetchedAt: Date.now() });
    const { rerender } = render(<SettingsAccount />);
    expect(screen.getByText("登录方式: Google")).toBeInTheDocument();

    useAuth.setState({ snapshot: makeIntlSnapshot("github"), lastFetchedAt: Date.now() });
    rerender(<SettingsAccount />);
    expect(screen.getByText("登录方式: GitHub")).toBeInTheDocument();
  });

  it("点击 Google 登录后展开高级粘贴令牌:自动预选 google 并透传第 3 参;切回 auto 则透传 auto", async () => {
    vi.mocked(authStartGoogle).mockResolvedValue(undefined as never);
    vi.mocked(authCompleteCallback).mockResolvedValue(makeIntlSnapshot("google") as never);
    const user = userEvent.setup();
    render(<SettingsAccount />);

    await user.click(screen.getByTestId("account-login-google"));
    expect(useAuth.getState().lastOAuthProvider).toBe("google");

    await user.click(screen.getByTestId("account-advanced-toggle"));
    const providerSelect = screen.getByTestId("account-advanced-provider") as HTMLSelectElement;
    expect(providerSelect.value).toBe("google");

    const rtField = screen.getByTestId("account-advanced-refresh-token");
    await user.type(rtField, "rt_google_pasted");
    await user.click(screen.getByTestId("account-advanced-submit"));

    expect(authCompleteCallback).toHaveBeenCalledWith("", "rt_google_pasted", "google");

    // 登出后切回手动粘贴并选 auto → 显式透传 "auto"（跳过残留 pending_login_provider）
    vi.mocked(authCompleteCallback).mockClear();
    vi.mocked(authCompleteCallback).mockResolvedValue(makeIntlSnapshot("github") as never);
    useAuth.setState({ snapshot: null, lastOAuthProvider: null });

    await user.selectOptions(screen.getByTestId("account-advanced-provider"), "auto");
    await user.type(screen.getByTestId("account-advanced-refresh-token"), "rt_auto");
    await user.click(screen.getByTestId("account-advanced-submit"));

    expect(authCompleteCallback).toHaveBeenCalledWith("", "rt_auto", "auto");
  });

  it("authStartGoogle / authStartGithub reject 时回滚 lastOAuthProvider、复位下拉并提示 toast", async () => {
    vi.mocked(authStartGoogle).mockRejectedValueOnce(new Error("open_url: blocked"));
    const user = userEvent.setup();
    render(<SettingsAccount />);

    await user.click(screen.getByTestId("account-login-google"));
    expect(useAuth.getState().lastOAuthProvider).toBeNull();
    expect(showToast).toHaveBeenCalledWith("error", expect.any(String));

    // 先保有先前记录的 google,再触发失败的 github 登录 → 回滚到 google
    useAuth.setState({ lastOAuthProvider: "google" });
    vi.mocked(authStartGithub).mockRejectedValueOnce(new Error("open_url: blocked"));
    await user.click(screen.getByTestId("account-login-github"));
    expect(useAuth.getState().lastOAuthProvider).toBe("google");

    // 挂载期间 lastOAuthProvider 归 null(如深链登录完成/登出)→ manualProvider 复位为 auto
    await user.click(screen.getByTestId("account-advanced-toggle"));
    const select = screen.getByTestId("account-advanced-provider") as HTMLSelectElement;
    expect(select.value).toBe("google");
    useAuth.setState({ lastOAuthProvider: null });
    await vi.waitFor(() => expect(select.value).toBe("auto"));
  });

  it("在途发起登录期间禁用双按钮并由 loginPendingRef 防并发连点", async () => {
    let resolvePending!: () => void;
    vi.mocked(authStartGoogle).mockImplementationOnce(
      () => new Promise<void>((resolve) => { resolvePending = resolve; }) as never
    );
    const user = userEvent.setup();
    render(<SettingsAccount />);

    const googleBtn = screen.getByTestId("account-login-google");
    const githubBtn = screen.getByTestId("account-login-github");

    await user.click(googleBtn);
    expect(googleBtn).toBeDisabled();
    expect(githubBtn).toBeDisabled();
    await user.click(githubBtn);
    expect(authStartGithub).not.toHaveBeenCalled();

    resolvePending();
    await vi.waitFor(() => expect(googleBtn).not.toBeDisabled());
    expect(githubBtn).not.toBeDisabled();
  });
});
