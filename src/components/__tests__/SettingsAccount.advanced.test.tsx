// Round-137 粘贴登录令牌兜底测试：Settings → 账户 → 高级 → 粘贴 token 入口
//
// 背景：round-137 OAuth 改走系统浏览器 + bridge 页 + OS scheme。扫码后
// kaya 没自动打开时，user 从浏览器登录完成页的「复制登录令牌」按钮拿
// refresh_token 粘到 kaya，走 auth_complete_callback 完成登录。

import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, waitFor, cleanup, configure } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { invokeMock } from "../../test/setup";

vi.mock("../../lib/tauri", async () => {
  const actual = await vi.importActual<typeof import("../../lib/tauri")>(
    "../../lib/tauri",
  );
  return {
    ...actual,
    invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args),
  };
});

// SettingsAccount 通过 tauri-shim 调 invoke；这里给 mock auth state 一个
// snapshot 让 SettingsAccount 走"已登录"分支。
// round-137 review 修复后,高级折叠在 logged-in / logged-out 两个视图都渲染
// (paste-token 主用例就是「首次登录失败」),下方有专门的 logged-out 用例。
vi.mock("../../lib/store", () => ({
  useStore: <T,>(selector: (s: unknown) => T): T => {
    return selector({});
  },
}));

// review round-2:双 toast 抑制断言需要拦截 showToast。
vi.mock("../../lib/toast", () => ({
  showToast: vi.fn(),
}));

// 2026-09-14:SMB 卷 + 高并发 worker(test:fast 的 vmForks×8)下,RTL
// 渲染 + userEvent 的墙钟会超 vitest 默认 5s、waitFor 默认 1s —— 绝对
// 墙钟阈值类 flake(AGENTS.md 时序三反模式 §1),孤立单跑必绿、与断言
// 语义无关。文件级放宽两者;根治(条件等待化)另立项。
vi.setConfig({ testTimeout: 20_000 });
configure({ asyncUtilTimeout: 10_000 });

import { useAuth } from "../../lib/auth";
import { SettingsAccount } from "../SettingsAccount";
import { showToast } from "../../lib/toast";

describe("SettingsAccount — 高级 / 粘贴 token 入口", () => {
  beforeEach(() => {
    cleanup();
    invokeMock.mockReset();
    invokeMock.mockResolvedValue(undefined);
    // 默认给一个 logged-in snapshot
    useAuth.setState({
      snapshot: {
        user_id: "usr_test",
        provider: "wechat",
        nickname: "test",
        email: "t@e.com",
        plan: "monthly",
        status: "active", has_access: true,
        trial_started_at: null,
        trial_expires_at: null,
        subscription_expires_at: "2027-12-02T00:00:00Z",
        verified_at: new Date().toISOString(),
      },
      lastFetchedAt: Date.now(),
      requestSettingsOpen: false,
    });
  });

  afterEach(() => {
    cleanup();
    useAuth.setState({ snapshot: null, lastFetchedAt: null });
  });

  it("高级折叠默认收起；点击展开后显示 access_token 输入框", async () => {
    const user = userEvent.setup();
    render(<SettingsAccount />);

    // 高级折叠 content 默认不渲染
    expect(
      screen.queryByTestId("account-advanced-content")
    ).not.toBeInTheDocument();

    // 点击切换按钮
    await user.click(screen.getByTestId("account-advanced-toggle"));

    // content 出现
    expect(
      screen.getByTestId("account-advanced-content")
    ).toBeInTheDocument();
    expect(
      screen.getByTestId("account-advanced-access-token")
    ).toBeInTheDocument();
    expect(
      screen.getByTestId("account-advanced-refresh-token")
    ).toBeInTheDocument();
  });

  it("refresh_token 为空时 submit 按钮 disabled（即使填了 access_token）", async () => {
    const user = userEvent.setup();
    render(<SettingsAccount />);
    await user.click(screen.getByTestId("account-advanced-toggle"));

    const submitBtn = screen.getByTestId("account-advanced-submit");
    expect(submitBtn).toBeDisabled();

    // round-137:refresh_token 必填 —— 只填 access_token 仍 disabled
    await user.type(
      screen.getByTestId("account-advanced-access-token"),
      "only_at"
    );
    expect(submitBtn).toBeDisabled();
    // disabled 按钮点击不触发 onSubmitToken → 不发 invoke
    await user.click(submitBtn);
    expect(invokeMock).not.toHaveBeenCalledWith(
      "auth_complete_callback",
      expect.anything()
    );
  });

  it("填入 refresh_token 后调 auth_complete_callback；成功后 toast + 清空输入框", async () => {
    const user = userEvent.setup();
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "auth_complete_callback") {
        return {
          user_id: "usr_from_token",
          provider: "wechat",
          nickname: "test",
          email: "t@e.com",
          plan: "monthly",
          status: "active", has_access: true,
          trial_started_at: null,
          trial_expires_at: null,
          subscription_expires_at: "2027-12-02T00:00:00Z",
          verified_at: new Date().toISOString(),
        };
      }
      return undefined;
    });

    render(<SettingsAccount />);
    await user.click(screen.getByTestId("account-advanced-toggle"));

    const atField = screen.getByTestId(
      "account-advanced-access-token"
    ) as HTMLTextAreaElement;
    const rtField = screen.getByTestId(
      "account-advanced-refresh-token"
    ) as HTMLTextAreaElement;
    await user.type(atField, "manual_access_token_12345");
    await user.type(rtField, "manual_refresh_token_67890");

    const submitBtn = screen.getByTestId("account-advanced-submit");
    expect(submitBtn).not.toBeDisabled();
    await user.click(submitBtn);

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith(
        "auth_complete_callback",
        expect.objectContaining({
          args: expect.objectContaining({
            access_token: "manual_access_token_12345",
            refresh_token: "manual_refresh_token_67890",
          }),
        })
      );
    });

    // 输入框清空
    expect(atField.value).toBe("");
    expect(rtField.value).toBe("");
  });

  it("只填 refresh_token(access_token 留空)也能提交 —— access_token 为空字符串", async () => {
    const user = userEvent.setup();
    let capturedArgs: unknown = null;
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === "auth_complete_callback") {
        capturedArgs = args;
        return {
          user_id: "u",
          provider: "wechat",
          nickname: null,
          email: null,
          plan: "monthly",
          status: "active", has_access: true,
          trial_started_at: null,
          trial_expires_at: null,
          subscription_expires_at: "2027-12-02T00:00:00Z",
          verified_at: new Date().toISOString(),
        };
      }
      return undefined;
    });

    render(<SettingsAccount />);
    await user.click(screen.getByTestId("account-advanced-toggle"));
    const rtField = screen.getByTestId(
      "account-advanced-refresh-token"
    ) as HTMLTextAreaElement;
    await user.type(rtField, "rt_only");
    await user.click(screen.getByTestId("account-advanced-submit"));

    await waitFor(() => {
      expect(capturedArgs).toMatchObject({
        args: { access_token: "", refresh_token: "rt_only" },
      });
    });
  });

  it("Rust refresh 管线错误不本地 toast —— login-failed listener 已 toast(review round-2 双 toast 修复)", async () => {
    const { showToast } = await import("../../lib/toast");
    const user = userEvent.setup();
    // 三类 RefreshError Display 串 = 「已到达 Rust 且 Rust 无条件 emit
    // login-failed」(auth_tauri.rs::auth_complete_callback Err 分支):
    //   Fatal("refresh rejected …")/ Network(envelope)/ Unauthorized
    // ⚠️ Tauri invoke reject 的是裸 string(Rust Err(String)),不是
    // Error 对象 —— 必须 reject 字符串,否则 String(e) 带 "Error: " 前缀,
    // startsWith("refresh …") 识别不到(真实环境形态)。
    for (const rustErr of [
      "refresh rejected (no retry): 403",
      "refresh envelope code=40001",
      "refresh unauthorized (token dead)",
    ]) {
      vi.mocked(showToast).mockClear();
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === "auth_complete_callback") throw rustErr;
        return undefined;
      });
      const { unmount } = render(<SettingsAccount />);
      await user.click(screen.getByTestId("account-advanced-toggle"));
      await user.type(
        screen.getByTestId("account-advanced-refresh-token"),
        "rt_x"
      );
      await user.click(screen.getByTestId("account-advanced-submit"));
      await waitFor(() => {
        expect(invokeMock).toHaveBeenCalledWith(
          "auth_complete_callback",
          expect.anything()
        );
      });
      // catch 是 invoke reject 后的 microtask,给足 macrotask 确保已跑完
      await new Promise((r) => setTimeout(r, 50));
      expect(showToast).not.toHaveBeenCalled();
      unmount();
      cleanup();
    }
  });

  it("invoke 未到达 Rust(IPC/序列化错误)→ 本地兜底 toast 一次", async () => {
    const { showToast } = await import("../../lib/toast");
    const user = userEvent.setup();
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "auth_complete_callback") {
        throw "invalid args: missing field `refresh_token`";
      }
      return undefined;
    });
    render(<SettingsAccount />);
    await user.click(screen.getByTestId("account-advanced-toggle"));
    await user.type(
      screen.getByTestId("account-advanced-refresh-token"),
      "rt_x"
    );
    await user.click(screen.getByTestId("account-advanced-submit"));
    await waitFor(() => {
      expect(showToast).toHaveBeenCalledWith("error", expect.any(String));
    });
  });

  it("refresh_token 输入默认遮蔽(password),toggle 切换明文(安全审查 Task 4)", async () => {
    const user = userEvent.setup();
    render(<SettingsAccount />);
    await user.click(screen.getByTestId("account-advanced-toggle"));

    const rtField = screen.getByTestId(
      "account-advanced-refresh-token"
    ) as HTMLInputElement;
    // 默认遮蔽 —— refresh_token 是长期凭证,不应明文躺在屏幕上
    expect(rtField.type).toBe("password");

    const toggle = screen.getByTestId("account-advanced-refresh-token-toggle");
    await user.click(toggle);
    expect(rtField.type).toBe("text");
    await user.click(toggle);
    expect(rtField.type).toBe("password");
  });

  it("提交失败分支清空 refreshTokenInput(accessTokenInput 保留)(安全审查 Task 4)", async () => {
    const user = userEvent.setup();
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "auth_complete_callback") throw "refresh unauthorized";
      return undefined;
    });
    render(<SettingsAccount />);
    await user.click(screen.getByTestId("account-advanced-toggle"));

    const atField = screen.getByTestId(
      "account-advanced-access-token"
    ) as HTMLTextAreaElement;
    const rtField = screen.getByTestId(
      "account-advanced-refresh-token"
    ) as HTMLInputElement;
    await user.type(atField, "manual_access_token_12345");
    await user.type(rtField, "manual_refresh_token_67890");
    // R3:全量并发跑时 user.type 的 microtask 可能延迟,submit 前显式
    // 等值落到 DOM,避免按钮仍 disabled 导致用例挂起/断言失败。
    await waitFor(() => expect(rtField.value).toBe("manual_refresh_token_67890"));
    await waitFor(() => expect(atField.value).toBe("manual_access_token_12345"));
    await user.click(screen.getByTestId("account-advanced-submit"));

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith(
        "auth_complete_callback",
        expect.anything()
      );
    });
    // catch 是 invoke reject 后的 microtask,给足 macrotask 确保已跑完
    await new Promise((r) => setTimeout(r, 50));
    // 长期凭证失败即清(防肩窥/截屏残留);短 TTL access_token 保留可重试
    expect(rtField.value).toBe("");
    expect(atField.value).toBe("manual_access_token_12345");
  }, 15_000);
});

describe("SettingsAccount — 未登录视图也渲染高级折叠(review 修复 T3)", () => {
  it("snapshot=null 时高级折叠可达,粘贴 refresh_token 能完成登录", async () => {
    // beforeEach 默认给了 logged-in snapshot —— 本用例显式清掉
    useAuth.setState({ snapshot: null, lastFetchedAt: null });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "auth_complete_callback") {
        return {
          user_id: "usr_pasted",
          provider: "wechat",
          nickname: "pasted",
          email: null,
          plan: "monthly",
          status: "active", has_access: true,
          trial_started_at: null,
          trial_expires_at: null,
          subscription_expires_at: "2027-01-01T00:00:00Z",
          verified_at: new Date().toISOString(),
        };
      }
      return undefined;
    });

    render(<SettingsAccount />);
    // 未登录视图:登录按钮 + 高级折叠都在
    expect(screen.getByTestId("account-login-wechat")).toBeTruthy();
    await userEvent.click(screen.getByTestId("account-advanced-toggle"));
    const rtField = screen.getByTestId(
      "account-advanced-refresh-token"
    ) as HTMLInputElement;
    await userEvent.type(rtField, "bridge_copied_rt");
    // R3:全量并发下确保值已落到 controlled input 再点 submit。
    await waitFor(() => expect(rtField.value).toBe("bridge_copied_rt"));
    await userEvent.click(screen.getByTestId("account-advanced-submit"));

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("auth_complete_callback", {
        args: { access_token: "", refresh_token: "bridge_copied_rt" },
      });
    });
    await waitFor(() => {
      expect(useAuth.getState().snapshot?.user_id).toBe("usr_pasted");
    });
  }, 15_000);

  // ── review 覆盖率补全:已登录视图的 CTA 按钮 error 路径 ──
  // invoke reject → catch → toast error(finally 恢复 busy/refreshing 状态)。
  describe("logged-in CTA error paths", () => {
    beforeEach(() => {
      invokeMock.mockReset();
      invokeMock.mockRejectedValue(new Error("boom"));
      useAuth.setState({
        snapshot: {
          user_id: "usr_test",
          provider: "wechat",
          nickname: "test",
          email: "t@e.com",
          plan: "monthly",
          status: "active", has_access: true,
          trial_started_at: null,
          trial_expires_at: null,
          subscription_expires_at: "2027-12-02T00:00:00Z",
          verified_at: new Date().toISOString(),
        },
        lastFetchedAt: Date.now(),
      });
    });

    it("upgrade (monthly, trial plan) invoke failure → error toast (onUpgrade catch)", async () => {
      useAuth.setState({
        snapshot: {
          ...useAuth.getState().snapshot!,
          plan: "trial",
          trial_expires_at: new Date(Date.now() + 86400000 * 1.5).toISOString(),
        },
      });
      render(<SettingsAccount />);
      await userEvent.click(screen.getByTestId("account-cta-upgrade"));
      await waitFor(() => {
        expect(showToast).toHaveBeenCalledWith("error", expect.any(String));
      });
      // busyAction 恢复 null —— 按钮不永久禁用
      await waitFor(() => {
        expect(screen.getByTestId("account-cta-upgrade")).not.toBeDisabled();
      });
    });

    it("manage-web (console) invoke failure → error toast (onOpenConsole catch)", async () => {
      render(<SettingsAccount />);
      await userEvent.click(screen.getByTestId("account-cta-manage-web"));
      await waitFor(() => {
        expect(showToast).toHaveBeenCalledWith("error", expect.any(String));
      });
    });

    it("refresh invoke failure → error toast (onRefresh catch)", async () => {
      render(<SettingsAccount />);
      await userEvent.click(screen.getByTestId("account-cta-refresh"));
      await waitFor(() => {
        expect(showToast).toHaveBeenCalledWith("error", expect.any(String));
      });
      // refreshing 恢复 false
      await waitFor(() => {
        expect(screen.getByTestId("account-cta-refresh")).not.toBeDisabled();
      });
    });

    it("upgrade (yearly, monthly plan) invoke failure → error toast", async () => {
      render(<SettingsAccount />);
      await userEvent.click(screen.getByTestId("account-cta-upgrade-yearly"));
      await waitFor(() => {
        expect(showToast).toHaveBeenCalledWith("error", expect.any(String));
      });
    });
  });
});
