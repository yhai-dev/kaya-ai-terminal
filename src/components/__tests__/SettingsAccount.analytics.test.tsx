// SettingsAccount — 使用情况统计开关(2026-09-04,Task 12)
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent, cleanup } from "@testing-library/react";
import { invokeMock } from "../../test/setup";

vi.mock("../../lib/tauri", async () => {
  const actual = await vi.importActual<typeof import("../../lib/tauri")>("../../lib/tauri");
  return {
    ...actual,
    STAGING: false as boolean,
    invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args),
  };
});

// useStore mock 成可控 state(照 states.test.tsx 的 selector 形态)
const storeState = { analyticsEnabled: true };
const setAnalyticsEnabled = vi.fn((v: boolean) => { storeState.analyticsEnabled = v; });
vi.mock("../../lib/store", () => ({
  useStore: <T,>(selector: (s: unknown) => T): T =>
    selector({ analyticsEnabled: storeState.analyticsEnabled, setAnalyticsEnabled }),
}));

vi.mock("../../lib/toast", () => ({ showToast: vi.fn() }));
vi.mock("../../lib/confirmDialog", () => ({ askConfirm: vi.fn() }));

import { useAuth } from "../../lib/auth";
import { SettingsAccount } from "../SettingsAccount";
import { SettingsDataSharing } from "../SettingsDataSharing";

type Snapshot = NonNullable<ReturnType<typeof useAuth.getState>["snapshot"]>;

// 登录态 snapshot 造法照 states.test.tsx:未登录时组件渲染另一分支,
// analytics 开关只在已登录视图里。
function setLoggedIn() {
  const snapshot: Snapshot = {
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
  };
  useAuth.setState({
    snapshot,
    lastFetchedAt: Date.now(),
    requestSettingsOpen: false,
  });
}

describe("SettingsAccount analytics 开关", () => {
  beforeEach(() => {
    cleanup();
    storeState.analyticsEnabled = true;
    setAnalyticsEnabled.mockClear();
    invokeMock.mockReset();
    invokeMock.mockResolvedValue(undefined);
    setLoggedIn();
  });

  afterEach(() => {
    cleanup();
    useAuth.setState({ snapshot: null, lastFetchedAt: null });
  });

  it("渲染开关且即时写 store(不走 save)", () => {
    render(<SettingsDataSharing />);
    const toggle = screen.getByTestId("settings-analytics-enabled");
    expect(toggle).toBeChecked();
    fireEvent.click(toggle);
    expect(setAnalyticsEnabled).toHaveBeenCalledWith(false);
  });

  it("账户页不再加载数据共享编辑器", () => {
    render(<SettingsAccount />);
    expect(screen.queryByTestId("settings-analytics-enabled")).toBeNull();
    expect(screen.queryByTestId("usage-upload-card")).toBeNull();
    expect(invokeMock).not.toHaveBeenCalledWith("usage_upload_get_status");
  });
});
