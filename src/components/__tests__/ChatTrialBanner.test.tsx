// ChatTrialBanner 分支覆盖测试。
//
// 组件职责(Round-130 spec §6.7):trial 剩 ≤ 2 天时显示「试用还剩 X 天,
// 升级以免中断」小条幅;完全过期由 ChatAuthGate 锁定,这里只显示中间态。
//
// 分支矩阵(共 7 个 early-return + 2 个渲染路径):
//   !snapshot / plan !== trial / status !== active / !trial_expires_at
//   / msLeft <= 0(已过期)/ daysLeft > 2(还很充裕)→ null
//   daysLeft ∈ [1,2] → 条幅 + 升级按钮
import { describe, it, expect, beforeEach, vi } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import { ChatTrialBanner } from "../ChatTrialBanner";
import { useAuth, type EntitlementSnapshot } from "../../lib/auth";

// authOpenPricing 走 Tauri IPC —— mock 掉,断言调用 + 失败 toast 路径。
vi.mock("../../lib/tauri", () => ({
  authOpenPricing: vi.fn(),
}));
vi.mock("../../lib/toast", () => ({
  showToast: vi.fn(),
}));

import { authOpenPricing } from "../../lib/tauri";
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
    // 默认 5 天后过期(> 2 天阈值,不显示)
    trial_expires_at: new Date(Date.now() + 86400000 * 5).toISOString(),
    subscription_expires_at: null,
    verified_at: "2026-07-29T12:00:00Z",
    ...overrides,
  };
}

describe("ChatTrialBanner", () => {
  beforeEach(() => {
    useAuth.setState({
      snapshot: null,
      loading: false,
      settled: true,
      lastFetchedAt: null,
    });
    vi.mocked(authOpenPricing).mockClear();
    vi.mocked(showToast).mockClear();
  });

  it("no snapshot → renders nothing", () => {
    const { container } = render(<ChatTrialBanner />);
    expect(container.firstChild).toBeNull();
  });

  it("plan !== trial → renders nothing", () => {
    useAuth.setState({ snapshot: makeSnapshot({ plan: "monthly" }) });
    const { container } = render(<ChatTrialBanner />);
    expect(container.firstChild).toBeNull();
  });

  it("status !== active → renders nothing", () => {
    useAuth.setState({
      snapshot: makeSnapshot({ status: "expired" }),
    });
    const { container } = render(<ChatTrialBanner />);
    expect(container.firstChild).toBeNull();
  });

  it("no trial_expires_at → renders nothing", () => {
    useAuth.setState({
      snapshot: makeSnapshot({ trial_expires_at: null }),
    });
    const { container } = render(<ChatTrialBanner />);
    expect(container.firstChild).toBeNull();
  });

  it("already expired (msLeft <= 0) → renders nothing (ChatAuthGate locks)", () => {
    useAuth.setState({
      snapshot: makeSnapshot({
        trial_expires_at: new Date(Date.now() - 86400000).toISOString(),
      }),
    });
    const { container } = render(<ChatTrialBanner />);
    expect(container.firstChild).toBeNull();
  });

  it("more than 2 days left → renders nothing", () => {
    // makeSnapshot 默认 5 天后过期
    useAuth.setState({ snapshot: makeSnapshot() });
    const { container } = render(<ChatTrialBanner />);
    expect(container.firstChild).toBeNull();
  });

  it("≤ 2 days left → renders banner with remaining days", () => {
    useAuth.setState({
      snapshot: makeSnapshot({
        trial_expires_at: new Date(Date.now() + 86400000 * 1.5).toISOString(),
      }),
    });
    render(<ChatTrialBanner />);
    // Math.ceil(1.5 天) = 2 天
    expect(screen.getByTestId("chat-trial-banner")).toBeInTheDocument();
    expect(screen.getByTestId("chat-trial-banner").textContent).toContain("2");
    expect(screen.getByTestId("chat-trial-banner-upgrade")).toBeInTheDocument();
  });

  it("exactly 2 days left → shows (boundary: <= threshold)", () => {
    useAuth.setState({
      snapshot: makeSnapshot({
        // 2 天整:Math.ceil == 2 == 阈值,应显示
        trial_expires_at: new Date(Date.now() + 86400000 * 2).toISOString(),
      }),
    });
    render(<ChatTrialBanner />);
    expect(screen.getByTestId("chat-trial-banner")).toBeInTheDocument();
  });

  it("upgrade button opens pricing page", () => {
    vi.mocked(authOpenPricing).mockResolvedValue(undefined as never);
    useAuth.setState({
      snapshot: makeSnapshot({
        trial_expires_at: new Date(Date.now() + 86400000 * 1.5).toISOString(),
      }),
    });
    render(<ChatTrialBanner />);
    fireEvent.click(screen.getByTestId("chat-trial-banner-upgrade"));
    expect(authOpenPricing).toHaveBeenCalledWith("monthly");
  });

  it("upgrade button failure surfaces a toast (was silent)", async () => {
    vi.mocked(authOpenPricing).mockRejectedValue(
      new Error("platform: open failed"),
    );
    useAuth.setState({
      snapshot: makeSnapshot({
        trial_expires_at: new Date(Date.now() + 86400000 * 1.5).toISOString(),
      }),
    });
    render(<ChatTrialBanner />);
    fireEvent.click(screen.getByTestId("chat-trial-banner-upgrade"));
    await waitFor(() => {
      expect(vi.mocked(showToast)).toHaveBeenCalled();
    });
    // error 消息走 loginErrorKey 映射 —— 至少确认 toast 被调而非静默
    expect(vi.mocked(showToast).mock.calls[0]?.[0]).toBe("error");
  });
});
