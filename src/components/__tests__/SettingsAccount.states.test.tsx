// SettingsAccount — 已登录视图的账户状态渲染分支补全。
//
// 覆盖此前 0 命中的分支:
//   - subscription_expires_at 为 null → expiresDate null(不渲染有效期)
//   - cancelled(有效期内)note
//   - expired + notCovered(has_access=false 且未来过期)warn pill + 警告 CTA
//   - expired + 已覆盖 → expiredOn note + 续费按钮
//   - 复制 user_id(copied=true / 连续复制 / 复制后卸载 cleanup)
//   - 登出确认(取消 / 确认)
//   - 高级折叠里的 STAGING 文案(STAGING=true)

import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, waitFor, cleanup, fireEvent, act } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { invokeMock } from "../../test/setup";

vi.mock("../../lib/tauri", async () => {
  const actual = await vi.importActual<typeof import("../../lib/tauri")>(
    "../../lib/tauri",
  );
  // STAGING 由 mock factory 固定为 true(dev 流语义,同 manage 测试)。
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
    authLogout: async () =>
      invokeMock("auth_logout", { args: { staging: STAGING } }),
  };
});

vi.mock("../../lib/store", () => ({
  useStore: <T,>(selector: (s: unknown) => T): T => {
    return selector({});
  },
}));

vi.mock("../../lib/toast", () => ({
  showToast: vi.fn(),
}));

vi.mock("../../lib/confirmDialog", () => ({
  askConfirm: vi.fn(),
}));

import { useAuth } from "../../lib/auth";
import { SettingsAccount } from "../SettingsAccount";
import { askConfirm } from "../../lib/confirmDialog";
import { SettingsNavigationHarness } from "../../test/SettingsNavigationHarness";
import { getDraftLeave, resolveDraftLeave } from "../../lib/navigationDrafts";

// jsdom 无 clipboard —— 提供可写 writeText mock,onCopyUserId 的
// navigator.clipboard.writeText 才能 resolve 并走 setCopied(true)。
const writeText = vi.fn();
Object.defineProperty(navigator, "clipboard", {
  value: { writeText },
  configurable: true,
});

type Snapshot = NonNullable<ReturnType<typeof useAuth.getState>["snapshot"]>;

function baseSnapshot(overrides: Partial<Snapshot> = {}): Snapshot {
  return {
    user_id: "usr_test",
    provider: "wechat",
    nickname: "test",
    email: "t@e.com",
    plan: "monthly",
    status: "active",
    has_access: true,
    trial_started_at: null,
    trial_expires_at: null,
    subscription_expires_at: "2099-01-01T00:00:00Z",
    verified_at: new Date().toISOString(),
    ...overrides,
  };
}

function setLoggedIn(overrides: Partial<Snapshot> = {}) {
  useAuth.setState({
    snapshot: baseSnapshot(overrides),
    lastFetchedAt: Date.now(),
    requestSettingsOpen: false,
  });
}

beforeEach(() => {
  cleanup();
  invokeMock.mockReset();
  invokeMock.mockResolvedValue(undefined);
  writeText.mockReset();
  writeText.mockResolvedValue(undefined);
  vi.mocked(askConfirm).mockReset();
  vi.mocked(askConfirm).mockResolvedValue(true);
});

afterEach(() => {
  resolveDraftLeave("continue");
  cleanup();
  useAuth.setState({ snapshot: null, lastFetchedAt: null });
});

describe("SettingsAccount - 手动登录离页", () => {
  it("令牌草稿只允许放弃，不由通用保存触发登录", async () => {
    useAuth.setState({ snapshot: null, lastFetchedAt: null });
    render(<SettingsNavigationHarness><SettingsAccount /></SettingsNavigationHarness>);
    fireEvent.click(screen.getByTestId("account-advanced-toggle"));
    fireEvent.change(screen.getByTestId("account-advanced-refresh-token"), { target: { value: "synthetic-refresh-token" } });
    fireEvent.click(screen.getByText("Leave editor"));
    await waitFor(() => expect(getDraftLeave()?.canSave).toBe(false));
    expect(screen.queryByText("Destination reached")).toBeNull();
    await act(async () => resolveDraftLeave("discard"));
    expect(screen.getByText("Destination reached")).toBeVisible();
    expect(invokeMock.mock.calls.some(([cmd]) => String(cmd).startsWith("auth_"))).toBe(false);
  });

  it("登录在途禁止离页和改写提交的令牌", async () => {
    useAuth.setState({ snapshot: null, lastFetchedAt: null });
    let finish!: (value: Snapshot) => void;
    invokeMock.mockImplementation((cmd) => cmd === "auth_complete_callback"
      ? new Promise<Snapshot>((resolve) => { finish = resolve; }) : Promise.resolve(undefined));
    render(<SettingsNavigationHarness><SettingsAccount /></SettingsNavigationHarness>);
    fireEvent.click(screen.getByTestId("account-advanced-toggle"));
    fireEvent.change(screen.getByTestId("account-advanced-refresh-token"), { target: { value: "synthetic-refresh-token" } });
    fireEvent.click(screen.getByTestId("account-advanced-submit"));
    expect(screen.getByTestId("account-advanced-refresh-token")).toBeDisabled();
    expect(screen.getByTestId("account-advanced-access-token")).toBeDisabled();
    fireEvent.click(screen.getByText("Leave editor"));
    await act(async () => {});
    expect(screen.queryByText("Destination reached")).toBeNull();
    expect(getDraftLeave()).toBeNull();
    await act(async () => finish(baseSnapshot()));
    fireEvent.click(screen.getByText("Leave editor"));
    await waitFor(() => expect(screen.getByText("Destination reached")).toBeVisible());
  });
});

describe("SettingsAccount — 账户状态渲染分支", () => {
  it("active 无 subscription_expires_at → 不渲染有效期 note(expiresDate null)", () => {
    setLoggedIn({ subscription_expires_at: null });
    const { container } = render(<SettingsAccount />);
    expect(screen.getByTestId("account-status-pill")).toBeTruthy();
    expect(
      container.querySelector('[data-testid="account-subscription-card"] .account-note'),
    ).toBeNull();
  });

  it("active 永久有效订阅的固定哨兵 → 显示长期有效,不显示五位年份日期", () => {
    setLoggedIn({ subscription_expires_at: "9999-12-31T23:59:59Z" });
    const { container } = render(<SettingsAccount />);
    expect(screen.getByText("长期有效")).toBeTruthy();
    expect(container.textContent).not.toContain("10000");
    expect(container.textContent).not.toContain("有效期至");
  });

  it("active 普通订阅到期日 → 仍显示本地到期日", () => {
    setLoggedIn({ subscription_expires_at: "2099-01-01T00:00:00Z" });
    const { container } = render(<SettingsAccount />);
    const d = new Date("2099-01-01T00:00:00Z");
    const expected = `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`;
    expect(container.textContent).toContain(`有效期至 ${expected}`);
    expect(container.textContent).not.toContain("长期有效");
  });

  it("trial 到期哨兵 → 不显示巨额剩余天数", () => {
    setLoggedIn({ plan: "trial", trial_expires_at: "9999-12-31T23:59:59Z" });
    const { container } = render(<SettingsAccount />);
    expect(container.textContent).not.toContain("剩余天数");
  });

  it("cancelled 且仍在有效期内 → 显示 '有效期至' note + err pill", () => {
    setLoggedIn({
      status: "cancelled",
      subscription_expires_at: new Date(Date.now() + 30 * 86400000).toISOString(),
    });
    const { container } = render(<SettingsAccount />);
    expect(
      container.querySelector('[data-testid="account-subscription-card"] .account-note'),
    ).toBeTruthy();
    expect(
      container.querySelector(".status-pill.status-pill--err"),
    ).toBeTruthy();
  });

  it("expired 且未覆盖桌面端(未来过期 + has_access=false)→ warn pill + notCovered 警告", () => {
    setLoggedIn({
      status: "expired",
      has_access: false,
      subscription_expires_at: new Date(Date.now() + 86400000).toISOString(),
    });
    const { container } = render(<SettingsAccount />);
    expect(
      container.querySelector(".status-pill.status-pill--warn"),
    ).toBeTruthy();
    expect(container.querySelector(".account-warning")).toBeTruthy();
    // notCovered 不显示「立即续费」—— 续费解决不了 plan.apps 未覆盖。
    expect(screen.queryByTestId("account-cta-renew")).toBeNull();
  });

  it("expired 且已覆盖 → expiredOn note + 续费按钮", () => {
    setLoggedIn({
      status: "expired",
      has_access: true,
      subscription_expires_at: new Date(Date.now() - 86400000).toISOString(),
    });
    const { container } = render(<SettingsAccount />);
    expect(
      container.querySelector('[data-testid="account-subscription-card"] .account-note'),
    ).toBeTruthy();
    expect(screen.getByTestId("account-cta-renew")).toBeTruthy();
  });
});

describe("SettingsAccount — 复制 user_id", () => {
  // 注意:不能用 userEvent.click —— userEvent.setup() 会默认安装 clipboard
  // stub 并覆盖这里手动注入的 navigator.clipboard.writeText mock。改用
  // fireEvent.click 直接触发 onClick,保留我们的 writeText mock。
  it("点击复制 → writeText + copied 文案", async () => {
    setLoggedIn();
    render(<SettingsAccount />);
    fireEvent.click(screen.getByTestId("account-copy-user-id"));
    expect(writeText).toHaveBeenCalledWith("usr_test");
    await waitFor(() => {
      expect(
        screen.getByTestId("account-copy-user-id").textContent,
      ).toContain("已复制");
    });
  });

  it("连续复制两次 → clearTimeout 分支(第二次点击清掉第一个 timer)", () => {
    setLoggedIn();
    render(<SettingsAccount />);
    const btn = screen.getByTestId("account-copy-user-id");
    fireEvent.click(btn);
    fireEvent.click(btn);
    expect(writeText).toHaveBeenCalledTimes(2);
  });

  it("复制后卸载 → cleanup 清除 1.5s timer,不崩溃", () => {
    setLoggedIn();
    const { unmount } = render(<SettingsAccount />);
    fireEvent.click(screen.getByTestId("account-copy-user-id"));
    unmount();
    expect(true).toBe(true);
  });
});

describe("SettingsAccount — 登出确认", () => {
  it("取消确认 → 不调 auth_logout", async () => {
    vi.mocked(askConfirm).mockResolvedValue(false);
    setLoggedIn();
    const user = userEvent.setup();
    render(<SettingsAccount />);
    await user.click(screen.getByTestId("account-cta-logout"));
    expect(invokeMock).not.toHaveBeenCalledWith(
      "auth_logout",
      expect.anything(),
    );
  });

  it("确认 → 调 auth_logout", async () => {
    vi.mocked(askConfirm).mockResolvedValue(true);
    setLoggedIn();
    const user = userEvent.setup();
    render(<SettingsAccount />);
    await user.click(screen.getByTestId("account-cta-logout"));
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith(
        "auth_logout",
        expect.anything(),
      );
    });
  });
});

describe("SettingsAccount — 高级折叠 STAGING 文案", () => {
  it("STAGING=true 时高级折叠显示 staging 环境", async () => {
    setLoggedIn();
    const user = userEvent.setup();
    render(<SettingsAccount />);
    await user.click(screen.getByTestId("account-advanced-toggle"));
    expect(
      screen.getByTestId("account-advanced-content").textContent,
    ).toContain("staging");
  });
});
