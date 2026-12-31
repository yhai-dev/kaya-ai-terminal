// 2026-08-04 review: AccountChip 冷启动占位 —— settled=false 期间不再
// 返回 null(此前 AccountChip 在 boot 链落定前消失,用户看不到登录入口),
// 渲染**可点击**登录占位按钮(随后续 review 修订:不是 disabled —— 第一次
// keychain Deny 后退避间隔内必须可点,不等第二次落定)。文案用中性
// 「确认登录状态…」,避免已登录用户 boot 时闪现「未登录」。
import { describe, it, expect, beforeEach, vi } from "vitest";
import { render, screen } from "@testing-library/react";
import { AccountChip } from "../AccountChip";
import { useAuth, type EntitlementSnapshot } from "../../lib/auth";

vi.mock("../../lib/tauri", () => ({
  authStartWechat: vi.fn(),
  authStartGithub: vi.fn(),
  REGION: "cn",
}));
vi.mock("../../lib/toast", () => ({
  showToast: vi.fn(),
}));
import { authStartWechat } from "../../lib/tauri";
import { showToast } from "../../lib/toast";

function makeSnapshot(
  overrides: Partial<EntitlementSnapshot> = {},
): EntitlementSnapshot {
  return {
    user_id: "usr_test",
    provider: "wechat",
    nickname: "test",
    email: null,
    plan: "trial",
    status: "active",
    has_access: true,
    trial_started_at: "2026-07-29T00:00:00Z",
    trial_expires_at: new Date(Date.now() + 86400000 * 5).toISOString(),
    subscription_expires_at: null,
    verified_at: "2026-07-29T12:00:00Z",
    ...overrides,
  };
}

describe("AccountChip — settled 占位(2026-08-04 review)", () => {
  beforeEach(() => {
    useAuth.setState({
      snapshot: null,
      loading: false,
      settled: false,
      lastFetchedAt: null,
      requestSettingsOpen: false,
    });
    vi.mocked(authStartWechat).mockClear();
    vi.mocked(showToast).mockClear();
  });

  it("settled=false 且无 snapshot → 渲染可点击登录占位(不返回 null)", () => {
    render(<AccountChip onOpenSettings={() => {}} />);
    const chip = screen.getByTestId("account-chip-pending");
    expect(chip).toBeInTheDocument();
    // 2026-08-04 review 修订:占位**可点击**(不再 disabled)—— 用户反馈
    // 第一次 keychain Deny 后、第二次弹窗前(退避间隔内)按钮点了没反应,
    // 只能干等第二次落定。可点即走登录流程(authStartWechat),无妨。
    expect(chip).not.toBeDisabled();
    // 占位不是「未登录」数据态(仍走 pending 分支,logged-out 真态在 settled)。
    expect(screen.queryByTestId("account-chip-logged-out")).toBeNull();
    expect(screen.queryByTestId("account-chip-logged-in")).toBeNull();
  });

  it("已登录 → 渲染 logged-in chip(不看 settled)", () => {
    useAuth.setState({ snapshot: makeSnapshot() });
    render(<AccountChip onOpenSettings={() => {}} />);
    expect(screen.getByTestId("account-chip-logged-in")).toBeInTheDocument();
    expect(screen.queryByTestId("account-chip-pending")).toBeNull();
  });

  it("settled=true 且无 snapshot → 可点击 logged-out chip(真未登录)", () => {
    useAuth.setState({ settled: true });
    render(<AccountChip onOpenSettings={() => {}} />);
    const chip = screen.getByTestId("account-chip-logged-out");
    expect(chip).toBeInTheDocument();
    expect(chip).not.toBeDisabled();
    expect(screen.queryByTestId("account-chip-pending")).toBeNull();
  });

  it("pending chip click → authStartWechat called; failure surfaces toast", async () => {
    vi.mocked(authStartWechat).mockRejectedValue(new Error("boom"));
    useAuth.setState({ snapshot: null, settled: false });
    render(<AccountChip onOpenSettings={() => {}} />);
    screen.getByTestId("account-chip-pending").click();
    await vi.waitFor(() => {
      expect(vi.mocked(showToast)).toHaveBeenCalled();
    });
    expect(vi.mocked(showToast).mock.calls[0]?.[0]).toBe("error");
  });

  it("logged-out chip click → authStartWechat called (real login flow)", async () => {
    vi.mocked(authStartWechat).mockResolvedValue(undefined as never);
    useAuth.setState({ snapshot: null, settled: true });
    render(<AccountChip onOpenSettings={() => {}} />);
    screen.getByTestId("account-chip-logged-out").click();
    expect(authStartWechat).toHaveBeenCalledTimes(1);
  });

  it("logged-in chip: nickname is preferred, email falls back, user_id last", () => {
    // nickname 存在 → title 用 nickname
    useAuth.setState({
      snapshot: makeSnapshot(),
      settled: true,
    });
    const onOpenSettings = vi.fn();
    render(<AccountChip onOpenSettings={onOpenSettings} />);
    const chip = screen.getByTestId("account-chip-logged-in");
    expect(chip.getAttribute("title")).toContain("test");
    // 点击 → onOpenSettings(打开 Settings → 账户)
    chip.click();
    expect(onOpenSettings).toHaveBeenCalledTimes(1);
  });

  it("logged-in chip: email fallback when nickname missing", () => {
    useAuth.setState({
      snapshot: makeSnapshot({ nickname: null, email: "a@b.com" }),
      settled: true,
    });
    render(<AccountChip onOpenSettings={() => {}} />);
    expect(
      screen.getByTestId("account-chip-logged-in").getAttribute("title"),
    ).toContain("a@b.com");
  });

  it("logged-in chip: user_id fallback when nickname and email missing", () => {
    useAuth.setState({
      snapshot: makeSnapshot({ nickname: null, email: null }),
      settled: true,
    });
    render(<AccountChip onOpenSettings={() => {}} />);
    expect(
      screen.getByTestId("account-chip-logged-in").getAttribute("title"),
    ).toContain("usr_test");
  });
});
