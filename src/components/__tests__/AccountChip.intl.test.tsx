// intl region 分支:AccountChip 的 pending / logged-out 点击在 REGION="intl"
// 时打开 Settings → 账户页供用户选择 Google 或 GitHub 登录，不直接拉起单个 OAuth。
import { describe, it, expect, beforeEach, vi } from "vitest";
import { render, screen } from "@testing-library/react";
import { AccountChip } from "../AccountChip";
import { useAuth } from "../../lib/auth";

vi.mock("../../lib/tauri", () => ({
  authStartWechat: vi.fn(),
  authStartGithub: vi.fn(),
  authStartGoogle: vi.fn(),
  REGION: "intl",
}));
vi.mock("../../lib/toast", () => ({
  showToast: vi.fn(),
}));
import { authStartGithub, authStartGoogle, authStartWechat } from "../../lib/tauri";

describe("AccountChip — intl region (dual provider picker via Settings)", () => {
  beforeEach(() => {
    useAuth.setState({
      snapshot: null,
      loading: false,
      settled: false,
      lastFetchedAt: null,
      requestSettingsOpen: false,
    });
    vi.mocked(authStartGoogle).mockReset();
    vi.mocked(authStartGithub).mockReset();
    vi.mocked(authStartWechat).mockReset();
  });

  it("pending chip click → 打开 Settings 选登录方式 (intl), 不直接调 authStart*", () => {
    const onOpenSettings = vi.fn();
    useAuth.setState({ snapshot: null, settled: false });
    render(<AccountChip onOpenSettings={onOpenSettings} />);
    screen.getByTestId("account-chip-pending").click();
    expect(onOpenSettings).toHaveBeenCalledTimes(1);
    expect(authStartGoogle).not.toHaveBeenCalled();
    expect(authStartGithub).not.toHaveBeenCalled();
    expect(authStartWechat).not.toHaveBeenCalled();
  });

  it("logged-out chip click → 打开 Settings 选登录方式 (intl) 且 tooltip 为「登录」", () => {
    const onOpenSettings = vi.fn();
    useAuth.setState({ snapshot: null, settled: true });
    render(<AccountChip onOpenSettings={onOpenSettings} />);
    const chip = screen.getByTestId("account-chip-logged-out");
    expect(chip).toHaveAttribute("aria-label", "登录");
    expect(chip).toHaveAttribute("title", "登录");
    chip.click();
    expect(onOpenSettings).toHaveBeenCalledTimes(1);
    expect(authStartGoogle).not.toHaveBeenCalled();
    expect(authStartGithub).not.toHaveBeenCalled();
    expect(authStartWechat).not.toHaveBeenCalled();
  });
});
