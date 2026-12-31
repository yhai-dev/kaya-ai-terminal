// Settings → 账户 →「续费与订阅管理」入口测试
//
// 入口对所有已登录状态可见(含年付 —— 他们没有升级 CTA),点击走
// auth_open_console 打开 website /console(订阅管理 / 订单历史)。

import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, waitFor, cleanup } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { invokeMock } from "../../test/setup";

vi.mock("../../lib/tauri", async () => {
  const actual = await vi.importActual<typeof import("../../lib/tauri")>(
    "../../lib/tauri",
  );
  // P2-2 修复后 STAGING 由 VITE_YUNHOU_ENV 决定(去掉 DEV fallback)。
  // 实测(setup.ts stubEnv + vi.importActual):mock factory 内的 importActual
  // 加载的 tauri.ts 模块作用域 STAGING 仍被锁定为 false —— 与运行时直接
  // import("../lib/tauri")(stubEnv 生效,STAGING=true)行为不同。所以必须
  // 重写这三个 wrapper 走 invokeMock,并显式固定 STAGING=true(dev 流语义)。
  // wire shape 严格对齐真实实现(authOpenPricing 不传 plan 时 omit key,
  // 与 Rust AuthOpenPricingArgs.plan: Option<String> 一致)。
  const STAGING = true as boolean;
  return {
    ...actual,
    STAGING,
    invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args),
    authStartWechat: async () =>
      invokeMock("auth_start_wechat", { args: { staging: STAGING } }),
    authOpenPricing: async (plan?: unknown) =>
      invokeMock("auth_open_pricing", { args: { plan, staging: STAGING } }),
    authOpenConsole: async () =>
      invokeMock("auth_open_console", { args: { staging: STAGING } }),
  };
});

vi.mock("../../lib/store", () => ({
  useStore: <T,>(selector: (s: unknown) => T): T => {
    return selector({});
  },
}));

import { useAuth } from "../../lib/auth";
import { SettingsAccount } from "../SettingsAccount";

function setLoggedIn(plan: "monthly" | "yearly") {
  useAuth.setState({
    snapshot: {
      user_id: "usr_test",
      provider: "wechat",
      nickname: "test",
      email: "t@e.com",
      plan,
      status: "active",
      has_access: true,
      trial_started_at: null,
      trial_expires_at: null,
      subscription_expires_at: "2027-12-02T00:00:00Z",
      verified_at: new Date().toISOString(),
    },
    lastFetchedAt: Date.now(),
    requestSettingsOpen: false,
  });
}

describe("SettingsAccount — 网页端管理订阅入口", () => {
  beforeEach(() => {
    cleanup();
    invokeMock.mockReset();
    invokeMock.mockResolvedValue(undefined);
  });

  afterEach(() => {
    cleanup();
    useAuth.setState({ snapshot: null, lastFetchedAt: null });
  });

  it("月付用户可见,点击调 auth_open_console", async () => {
    setLoggedIn("monthly");
    const user = userEvent.setup();
    render(<SettingsAccount />);

    await user.click(screen.getByTestId("account-cta-manage-web"));

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("auth_open_console", {
        args: { staging: true },
      });
    });
  });

  it("年付用户(无升级 CTA)也可见管理入口", () => {
    setLoggedIn("yearly");
    render(<SettingsAccount />);

    expect(screen.getByTestId("account-cta-manage-web")).toBeInTheDocument();
    // 年付没有升级按钮,管理入口是唯一的网页跳转
    expect(
      screen.queryByTestId("account-cta-upgrade-yearly")
    ).not.toBeInTheDocument();
  });
});
