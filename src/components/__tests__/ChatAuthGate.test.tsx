// Round-4 review: ChatAuthGate 冷启动占位测试
//
// 冷启动时 snapshot 初始 null,init() 的 auth_get_snapshot 通常在 boot
// refresh 应用新快照前 resolve 为 null —— settled=false 期间渲染无按钮
// 占位(避免登录按钮闪现),boot 链事件(entitlement-updated / logged-out)
// 到达后落定到 children / 登录按钮。
import { describe, it, expect, beforeEach, vi } from "vitest";
import { render, screen, act, fireEvent } from "@testing-library/react";
import { useEffect, useState } from "react";
import { ChatAuthGate, useChatAccessLocked } from "../ChatAuthGate";
import {
  useAuth,
  subscribeAuthEvents,
  subscribeEntitlementRefresh,
  type EntitlementSnapshot,
} from "../../lib/auth";
import { useStore } from "../../lib/store";
import { listenMock, invokeMock } from "../../test/setup";

vi.mock("../../lib/tauri", () => ({
  authStartWechat: vi.fn(),
  authStartGithub: vi.fn(),
  authStartGoogle: vi.fn(),
  authOpenPricing: vi.fn(),
  authOpenConsole: vi.fn(),
  REGION: "cn",
}));
vi.mock("../../lib/toast", () => ({
  showToast: vi.fn(),
}));
import { authStartWechat, authOpenPricing, authOpenConsole } from "../../lib/tauri";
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
    // 未来才过期 → hasPaidAccess() === true
    trial_expires_at: new Date(Date.now() + 86400000 * 5).toISOString(),
    subscription_expires_at: null,
    verified_at: "2026-07-29T12:00:00Z",
    ...overrides,
  };
}

const child = <div data-testid="chat-child" />;

describe("ChatAuthGate — settled 门控(round-4)", () => {
  beforeEach(() => {
    useAuth.setState({
      snapshot: null,
      loading: false,
      settled: false,
      offlineRetrying: false,
      lastFetchedAt: null,
    });
    // 2026-08-25 两级门禁:provider 影响 gate 判定,逐例复位防跨用例泄漏
    useStore.setState({
      llm: { ...useStore.getState().llm, provider: "yunhou" },
    });
  });

  it("已登录且有资格 → 渲染 children(不看 settled)", () => {
    useAuth.setState({ snapshot: makeSnapshot() });
    render(<ChatAuthGate>{child}</ChatAuthGate>);
    expect(screen.getByTestId("chat-child")).toBeInTheDocument();
    expect(screen.queryByTestId("chat-auth-gate-pending")).toBeNull();
    expect(screen.queryByTestId("chat-auth-gate-locked")).toBeNull();
  });

  it("资格失效和恢复保留输入子树与本地草稿，隐藏期间 inert", () => {
    let mounts = 0;
    function Draft() {
      const [value, setValue] = useState("");
      useEffect(() => { mounts++; }, []);
      return <input aria-label="draft" value={value} onChange={(e) => setValue(e.target.value)} />;
    }
    useAuth.setState({ snapshot: makeSnapshot(), settled: true });
    render(<ChatAuthGate><Draft /></ChatAuthGate>);
    const input = screen.getByRole("textbox", { name: "draft" });
    fireEvent.change(input, { target: { value: "retain me" } });
    act(() => useAuth.setState({ snapshot: null }));
    expect(input).toBeInTheDocument();
    expect(input).not.toBeVisible();
    expect(input.closest("[inert]")).not.toBeNull();
    act(() => useAuth.setState({ snapshot: makeSnapshot() }));
    expect(screen.getByRole("textbox", { name: "draft" })).toBe(input);
    expect(input).toHaveValue("retain me");
    expect(mounts).toBe(1);
  });

  it("settled=false 且无 snapshot → 渲染占位(可点击登录按钮,非禁用)", () => {
    render(<ChatAuthGate>{child}</ChatAuthGate>);
    // 2026-08-04 review 修订:占位按钮**可点击**(不再 disabled)—— 用户
    // 反馈第一次 keychain Deny 后、第二次弹窗前(退避间隔内)按钮点了没
    // 反应,只能干等第二次落定。可点即走登录流程(authStartWechat),无妨。
    const pending = screen.getByTestId("chat-auth-gate-pending");
    expect(pending).toBeInTheDocument();
    const btn = pending.querySelector("button");
    expect(btn).not.toBeNull();
    expect(btn).not.toBeDisabled();
    expect(screen.getByTestId("chat-child")).not.toBeVisible();
  });

  it("settled=true 且无 snapshot → 登录按钮视图(真未登录)", () => {
    useAuth.setState({ settled: true });
    render(<ChatAuthGate>{child}</ChatAuthGate>);
    expect(screen.getByTestId("chat-auth-gate-locked")).toBeInTheDocument();
    expect(screen.getByTestId("chat-auth-gate-login")).toBeInTheDocument();
    expect(screen.queryByTestId("chat-auth-gate-pending")).toBeNull();
  });

  it("已登录但试用到期（无论是自备模型还是内置模型）均拦截，显示续费/升级门禁且无自由切换 BYOK 按钮", async () => {
    vi.mocked(authOpenPricing).mockClear();
    vi.mocked(authOpenPricing).mockResolvedValue(undefined as never);
    for (const provider of ["openai-compatible", "yunhou"] as const) {
      useStore.setState({
        llm: { ...useStore.getState().llm, provider },
      });
      useAuth.setState({
        settled: true,
        snapshot: makeSnapshot({
          plan: "trial",
          status: "expired",
          has_access: false,
          trial_expires_at: new Date(Date.now() - 86400000).toISOString(),
        }),
      });
      const { unmount } = render(<ChatAuthGate>{child}</ChatAuthGate>);
      expect(screen.getByTestId("chat-child")).not.toBeVisible();
      expect(screen.getByTestId("chat-auth-gate-renew")).toBeInTheDocument();
      const renewBtn = screen.getByTestId("chat-auth-gate-renew-btn");
      expect(renewBtn).toBeInTheDocument();
      expect(screen.queryByTestId("chat-auth-gate-byok-btn")).toBeNull();
      await act(async () => {
        renewBtn.click();
        await Promise.resolve();
      });
      unmount();
    }
    expect(authOpenPricing).toHaveBeenCalledWith("monthly");
    expect(authOpenPricing).toHaveBeenCalledTimes(2);
  });

  it("notCovered（订阅在未来但 has_access=false）→ 显示未覆盖提示与网页管理入口", async () => {
    vi.mocked(authOpenConsole).mockClear();
    vi.mocked(authOpenConsole).mockResolvedValue(undefined as never);
    useAuth.setState({
      settled: true,
      snapshot: makeSnapshot({
        plan: "monthly",
        status: "expired",
        has_access: false,
        trial_expires_at: null,
        subscription_expires_at: new Date(Date.now() + 86400000 * 10).toISOString(),
      }),
    });
    render(<ChatAuthGate>{child}</ChatAuthGate>);
    expect(screen.getByTestId("chat-child")).not.toBeVisible();
    expect(screen.getByTestId("chat-auth-gate-not-covered")).toBeInTheDocument();
    const manageBtn = screen.getByTestId("chat-auth-gate-manage-web");
    expect(manageBtn).toBeInTheDocument();
    expect(screen.queryByTestId("chat-auth-gate-renew")).toBeNull();
    await act(async () => {
      manageBtn.click();
      await Promise.resolve();
    });
    expect(authOpenConsole).toHaveBeenCalledTimes(1);
  });

  it("资格失效时按退避表 [30, 60, 120, 240, 480]s 轮询 checkEntitlement，恢复有效资格后停止", async () => {
    vi.useFakeTimers();
    const origCheck = useAuth.getState().checkEntitlement;
    try {
      const checkSpy = vi.fn().mockResolvedValue(undefined);
      useAuth.setState({
        settled: true,
        snapshot: makeSnapshot({
          plan: "monthly",
          status: "expired",
          has_access: false,
          trial_expires_at: null,
        }),
        checkEntitlement: checkSpy,
      });
      render(<ChatAuthGate>{child}</ChatAuthGate>);

      await act(async () => { vi.advanceTimersByTime(29_000); });
      expect(checkSpy).toHaveBeenCalledTimes(0);

      await act(async () => { vi.advanceTimersByTime(1_000); });
      expect(checkSpy).toHaveBeenCalledTimes(1);

      await act(async () => { vi.advanceTimersByTime(60_000); });
      expect(checkSpy).toHaveBeenCalledTimes(2);

      // 续费成功后停止后续轮询
      act(() => {
        useAuth.setState({
          snapshot: makeSnapshot({
            plan: "monthly",
            status: "active",
            has_access: true,
            subscription_expires_at: new Date(Date.now() + 86400000 * 30).toISOString(),
          }),
        });
      });
      await act(async () => { vi.advanceTimersByTime(600_000); });
      expect(checkSpy).toHaveBeenCalledTimes(2);
    } finally {
      useAuth.setState({ checkEntitlement: origCheck });
      vi.useRealTimers();
    }
  });

  // 事件链集成:占位 → boot 链事件 → 落定。listen 走 setup 的 listenMock,
  // 按事件名捕获 handler 后手动派发。
  async function captureHandlers() {
    const handlers = new Map<string, (e: { payload: unknown }) => void>();
    listenMock.mockImplementation(async (event, handler) => {
      handlers.set(event, handler);
      return () => {};
    });
    await subscribeAuthEvents();
    return handlers;
  }

  it("占位 → auth:logged-out 事件(真未登录 NoEntry)→ 显示登录按钮", async () => {
    const handlers = await captureHandlers();
    render(<ChatAuthGate>{child}</ChatAuthGate>);
    expect(screen.getByTestId("chat-auth-gate-pending")).toBeInTheDocument();

    act(() => handlers.get("auth:logged-out")!({ payload: undefined }));
    expect(screen.getByTestId("chat-auth-gate-locked")).toBeInTheDocument();
    expect(screen.getByTestId("chat-auth-gate-login")).toBeInTheDocument();
    expect(screen.queryByTestId("chat-auth-gate-pending")).toBeNull();
  });

  it("占位 → auth:entitlement-updated 事件(已登录 boot refresh 到达)→ children", async () => {
    const handlers = await captureHandlers();
    render(<ChatAuthGate>{child}</ChatAuthGate>);
    expect(screen.getByTestId("chat-auth-gate-pending")).toBeInTheDocument();

    act(() =>
      handlers.get("auth:entitlement-updated")!({ payload: makeSnapshot() }),
    );
    expect(screen.getByTestId("chat-child")).toBeInTheDocument();
    expect(screen.queryByTestId("chat-auth-gate-pending")).toBeNull();
  });

  it("auth:entitlement-updated 失权快照 → Chat 面板立即锁定并推进失权代际 (P1)", async () => {
    const handlers = await captureHandlers();
    const origCheck = useAuth.getState().checkEntitlement;
    const checkSpy = vi.fn().mockResolvedValue(undefined);
    useAuth.setState({
      snapshot: makeSnapshot(),
      settled: true,
      paidAccessLossEpoch: 0,
      checkEntitlement: checkSpy,
    });
    try {
      render(<ChatAuthGate>{child}</ChatAuthGate>);
      expect(screen.getByTestId("chat-child")).toBeInTheDocument();
      act(() =>
        handlers.get("auth:entitlement-updated")!({
          payload: makeSnapshot({
            plan: "monthly",
            status: "expired",
            has_access: false,
            trial_expires_at: null,
          }),
        }),
      );
      expect(screen.getByTestId("chat-child")).not.toBeVisible();
      expect(useAuth.getState().paidAccessLossEpoch).toBe(1);
    } finally {
      useAuth.setState({ checkEntitlement: origCheck });
    }
  });

  it("pending 占位按钮点击 → authStartWechat;失败 → toast(cover 51-54)", async () => {
    vi.mocked(authStartWechat).mockClear();
    vi.mocked(showToast).mockClear();
    vi.mocked(authStartWechat).mockRejectedValue(new Error("boom"));
    useAuth.setState({ snapshot: null, settled: false });
    render(<ChatAuthGate>{child}</ChatAuthGate>);
    const btn = screen.getByTestId("chat-auth-gate-pending").querySelector("button")!;
    await act(async () => {
      btn.click();
      await Promise.resolve();
    });
    expect(vi.mocked(showToast)).toHaveBeenCalled();
    expect(vi.mocked(showToast).mock.calls[0]?.[0]).toBe("error");
  });

  it("locked 登录按钮点击失败 → toast(cover 70-73)", async () => {
    vi.mocked(authStartWechat).mockClear();
    vi.mocked(showToast).mockClear();
    vi.mocked(authStartWechat).mockRejectedValue(new Error("boom"));
    useAuth.setState({ snapshot: null, settled: true });
    render(<ChatAuthGate>{child}</ChatAuthGate>);
    await act(async () => {
      screen.getByTestId("chat-auth-gate-login").click();
      await Promise.resolve();
    });
    expect(showToast).toHaveBeenCalled();
  });

  // ─── 2026-08-31 W4:退避耗尽的离线指示 + 手动重试 ───

  it("offlineRetrying + settled=false → 离线占位:提示 + 重试按钮 + 登录入口保留", () => {
    useAuth.setState({ snapshot: null, settled: false, offlineRetrying: true });
    render(<ChatAuthGate>{child}</ChatAuthGate>);
    const gate = screen.getByTestId("chat-auth-gate-offline");
    expect(gate).toBeInTheDocument();
    expect(
      screen.getByText("网络异常，登录状态后台重试中。网络恢复后自动完成，也可手动重试。")
    ).toBeInTheDocument();
    expect(screen.getByTestId("chat-auth-gate-retry")).toBeInTheDocument();
    // 登录入口不丢(2026-08-04 review 教训:占位必须有前进入口)
    expect(screen.getByTestId("chat-auth-gate-offline-login")).toBeInTheDocument();
    // 不再是无声 pending 占位
    expect(screen.queryByTestId("chat-auth-gate-pending")).toBeNull();
    expect(screen.getByTestId("chat-child")).not.toBeVisible();
  });

  it("offline 占位点「立即重试」→ auth_check_entitlement;成功 → 写入 snapshot + 清标志 → children", async () => {
    invokeMock.mockResolvedValue(makeSnapshot());
    useAuth.setState({ snapshot: null, settled: false, offlineRetrying: true });
    render(<ChatAuthGate>{child}</ChatAuthGate>);
    await act(async () => {
      screen.getByTestId("chat-auth-gate-retry").click();
      await Promise.resolve();
    });
    // invokeMock 第二参为 undefined(setup 的 invoke 包装恒传 args),
    // 用 calls 首元素断言命令名(与本文件轮询用例同款写法)。
    expect(invokeMock.mock.calls.map((c) => c[0])).toContain("auth_check_entitlement");
    // checkEntitlement 成功:settled 不动(事件语义)但 snapshot 写入 +
    // offlineRetrying 清掉 → gate 放行 children
    expect(useAuth.getState().offlineRetrying).toBe(false);
    expect(screen.getByTestId("chat-child")).toBeInTheDocument();
  });

  it("offline 占位点「立即重试」失败 → toast error,保持离线占位", async () => {
    vi.mocked(showToast).mockClear();
    invokeMock.mockRejectedValue(new Error("operation timed out"));
    useAuth.setState({ snapshot: null, settled: false, offlineRetrying: true });
    render(<ChatAuthGate>{child}</ChatAuthGate>);
    await act(async () => {
      screen.getByTestId("chat-auth-gate-retry").click();
      await Promise.resolve();
    });
    expect(invokeMock.mock.calls.map((c) => c[0])).toContain("auth_check_entitlement");
    expect(showToast).toHaveBeenCalledWith("error", "网络错误，请稍后重试");
    // 失败不清标志:仍是离线占位,可再点重试
    expect(useAuth.getState().offlineRetrying).toBe(true);
    expect(screen.getByTestId("chat-auth-gate-offline")).toBeInTheDocument();
  });

  it("offline 占位「立即重试」防连点(2026-08-31 R1):pending 期间禁用,连点只发一次", async () => {
    // checkEntitlement 每次都真打 /auth/refresh(rotate refresh_token)——
    // 弱网连点会把服务端打成 429;pending 期间按钮必须禁用。
    let rejectInvoke!: (e: unknown) => void;
    invokeMock.mockImplementation(
      () =>
        new Promise((_, reject) => {
          rejectInvoke = reject;
        }),
    );
    useAuth.setState({ snapshot: null, settled: false, offlineRetrying: true });
    render(<ChatAuthGate>{child}</ChatAuthGate>);
    const btn = screen.getByTestId("chat-auth-gate-retry");
    // 第一次点击 → 进入 pending,按钮禁用
    await act(async () => {
      btn.click();
      await Promise.resolve();
    });
    expect(btn).toBeDisabled();
    // 连点(disabled 按钮的 click 不派发事件,且 handler 内有守卫)→ 仍只有一次调用
    await act(async () => {
      btn.click();
      await Promise.resolve();
    });
    const calls = invokeMock.mock.calls
      .map((c) => c[0])
      .filter((n) => n === "auth_check_entitlement");
    expect(calls).toHaveLength(1);
    // 失败落地后按钮恢复可点(可再次手动重试)
    await act(async () => {
      rejectInvoke(new Error("operation timed out"));
      await Promise.resolve();
    });
    expect(screen.getByTestId("chat-auth-gate-retry")).not.toBeDisabled();
    expect(useAuth.getState().offlineRetrying).toBe(true);
  });

  it("占位 → auth:refresh-offline 事件(退避耗尽)→ 切离线占位", async () => {
    const handlers = await captureHandlers();
    render(<ChatAuthGate>{child}</ChatAuthGate>);
    expect(screen.getByTestId("chat-auth-gate-pending")).toBeInTheDocument();

    act(() => handlers.get("auth:refresh-offline")!({ payload: undefined }));
    expect(screen.getByTestId("chat-auth-gate-offline")).toBeInTheDocument();
    expect(screen.queryByTestId("chat-auth-gate-pending")).toBeNull();
  });

  it("已登录但试用到期 + 自备模型(openai-compatible)→ 同样拦截并展示续费入口", () => {
    useAuth.setState({
      settled: true,
      snapshot: makeSnapshot({
        trial_expires_at: new Date(Date.now() - 86400000).toISOString(),
      }),
    });
    useStore.setState({
      llm: { ...useStore.getState().llm, provider: "openai-compatible" },
    });
    render(<ChatAuthGate>{child}</ChatAuthGate>);
    expect(screen.getByTestId("chat-child")).not.toBeVisible();
    expect(screen.getByTestId("chat-auth-gate-renew")).toBeInTheDocument();
    expect(screen.queryByTestId("chat-auth-gate-byok-btn")).toBeNull();
  });

  it("试用自然到期(无认证事件)→ 门禁主动锁定并触发一次权威刷新", async () => {
    vi.useFakeTimers();
    try {
      const expiresInMs = 60_000;
      useAuth.setState({
        settled: true,
        snapshot: makeSnapshot({
          trial_expires_at: new Date(Date.now() + expiresInMs).toISOString(),
        }),
      });
      render(<ChatAuthGate>{child}</ChatAuthGate>);
      expect(screen.getByTestId("chat-child")).toBeVisible();
      invokeMock.mockClear();
      // 时间越过到期点:期间没有任何 store 事件。
      await act(async () => {
        vi.advanceTimersByTime(expiresInMs + 1_000);
      });
      expect(screen.getByTestId("chat-child")).not.toBeVisible();
      const refreshCalls = invokeMock.mock.calls
        .map((c) => c[0])
        .filter((n) => n === "auth_check_entitlement");
      expect(refreshCalls.length).toBe(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it("Chat + ChatAuthGate 双挂载:同一次到期只触发一次权威刷新(A6)", async () => {
    vi.useFakeTimers();
    try {
      const expiresInMs = 60_000;
      useAuth.setState({
        settled: true,
        snapshot: makeSnapshot({
          trial_expires_at: new Date(Date.now() + expiresInMs).toISOString(),
        }),
      });
      function ChatLockedProbe() {
        useChatAccessLocked();
        return null;
      }
      render(
        <>
          <ChatAuthGate>{child}</ChatAuthGate>
          <ChatLockedProbe />
        </>,
      );
      expect(screen.getByTestId("chat-child")).toBeVisible();
      invokeMock.mockClear();
      await act(async () => {
        vi.advanceTimersByTime(expiresInMs + 1_000);
      });
      const countRefresh = () =>
        invokeMock.mock.calls.filter(
          (c) => c[0] === "auth_check_entitlement",
        ).length;
      expect(countRefresh()).toBe(1);
      // 到期后不得继续重挂 50ms 定时器:时间继续走,不再刷新/重渲染。
      await act(async () => {
        vi.advanceTimersByTime(5_000);
      });
      expect(countRefresh()).toBe(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it("自然到期后的首次权威刷新失败,退避轮询仍会接手(A6)", async () => {
    vi.useFakeTimers();
    try {
      const expiresInMs = 60_000;
      useAuth.setState({
        settled: true,
        snapshot: makeSnapshot({
          trial_expires_at: new Date(Date.now() + expiresInMs).toISOString(),
        }),
      });
      render(<ChatAuthGate>{child}</ChatAuthGate>);
      invokeMock.mockClear();
      invokeMock.mockRejectedValue(new Error("network down"));
      const countRefresh = () =>
        invokeMock.mock.calls.filter(
          (c) => c[0] === "auth_check_entitlement",
        ).length;

      await act(async () => {
        vi.advanceTimersByTime(expiresInMs + 1_000);
      });
      expect(countRefresh()).toBe(1);

      // 首次失败没有 auth store 的 set;manager 的 accessListeners 仍要
      // 叫醒 ChatAuthGateNotice 的 deps=[] 退避 effect。
      await act(async () => {
        vi.advanceTimersByTime(30_000);
      });
      expect(countRefresh()).toBe(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it("后台到期回前台:全局订阅与到期 manager 共用一次 checkEntitlement(A6)", async () => {
    vi.useFakeTimers();
    const cleanup = subscribeEntitlementRefresh();
    try {
      const expiresInMs = 60_000;
      useAuth.setState({
        settled: true,
        snapshot: makeSnapshot({
          trial_expires_at: new Date(Date.now() + expiresInMs).toISOString(),
        }),
      });
      render(<ChatAuthGate>{child}</ChatAuthGate>);
      invokeMock.mockClear();
      invokeMock.mockResolvedValue(makeSnapshot());
      // 后台期间定时器尚未执行;回前台时全局 focus 订阅和 manager 各看
      // 到已过期。并发单飞必须把两次调用合为一次真实 auth_check。
      vi.setSystemTime(Date.now() + expiresInMs + 1_000);
      Object.defineProperty(document, "visibilityState", {
        configurable: true,
        value: "visible",
      });
      await act(async () => {
        document.dispatchEvent(new Event("visibilitychange"));
        await Promise.resolve();
      });
      expect(
        invokeMock.mock.calls.filter((c) => c[0] === "auth_check_entitlement"),
      ).toHaveLength(1);
    } finally {
      cleanup();
      vi.useRealTimers();
    }
  });

  it("完整卸载后 manager 停止:推进时钟、focus、visibilitychange 都不再触发认证 IPC(E1)", async () => {
    vi.useFakeTimers();
    try {
      const expiresInMs = 60_000;
      useAuth.setState({
        settled: true,
        snapshot: makeSnapshot({
          trial_expires_at: new Date(Date.now() + expiresInMs).toISOString(),
        }),
      });
      const { unmount } = render(<ChatAuthGate>{child}</ChatAuthGate>);
      expect(screen.getByTestId("chat-child")).toBeVisible();
      unmount();
      invokeMock.mockClear();
      await act(async () => {
        vi.advanceTimersByTime(expiresInMs + 1_000);
      });
      Object.defineProperty(document, "visibilityState", {
        configurable: true,
        value: "visible",
      });
      await act(async () => {
        window.dispatchEvent(new Event("focus"));
        document.dispatchEvent(new Event("visibilitychange"));
        await Promise.resolve();
      });
      expect(
        invokeMock.mock.calls.filter((c) => c[0] === "auth_check_entitlement"),
      ).toHaveLength(0);
    } finally {
      vi.useRealTimers();
    }
  });

});
