// SettingsRemote(2026-09-15,远程控制 Phase 1 任务 1-E)组件测试。
//
// 覆盖:opt-in 隐私文案存在 / 未登录与无付费引导态 / enable 流程 /
// entitlement 错误回滚(disable + 友好文案 + 开关复位)/ 状态轮询启停
// (fake timers,无墙钟断言)/ 设备名校验与保存。

import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, waitFor, cleanup, fireEvent, act } from "@testing-library/react";
import { invokeMock, setTestLocale } from "../../test/setup";

vi.mock("../../lib/toast", () => ({
  showToast: vi.fn(),
}));

import { useAuth } from "../../lib/auth";
import { showToast } from "../../lib/toast";
import { SettingsRemote } from "../SettingsRemote";
import type { RemoteStatus } from "../../lib/remote";
import { SettingsNavigationHarness } from "../../test/SettingsNavigationHarness";
import { getDraftLeave, resolveDraftLeave } from "../../lib/navigationDrafts";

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
  useAuth.setState({ snapshot: baseSnapshot(overrides) });
}

function setLoggedOut() {
  useAuth.setState({ snapshot: null, lastFetchedAt: null });
}

/** 可变后端状态:测试内改 current 即可模拟 enable/disable 后的翻转。 */
let current: RemoteStatus;

function mockBackend(initial: Partial<RemoteStatus> = {}) {
  const spaEnabled = initial.spa_enabled ?? initial.enabled ?? false;
  current = {
    running: false,
    connected: false,
    status: null,
    spa_enabled: spaEnabled,
    peer_enabled: false,
    enabled: spaEnabled,
    device_id: null,
    device_name: null,
    transport: null,
    incompatible_peers: [],
    last_error: null,
    last_frame_at: null,
    last_inbound_at: null,
    ...initial,
  };
  invokeMock.mockImplementation((cmd: string) => {
    if (cmd === "remote_status") return Promise.resolve({ ...current });
    if (cmd === "remote_enable") {
      current = {
        ...current,
        enabled: true,
        spa_enabled: true,
        running: true,
        connected: true,
        status: "online",
        transport: "online",
      };
      return Promise.resolve(undefined);
    }
    if (cmd === "remote_disable") {
      current = {
        ...current,
        enabled: false,
        spa_enabled: false,
        running: false,
        connected: false,
        status: null,
        transport: null,
      };
      return Promise.resolve(undefined);
    }
    return Promise.resolve(undefined);
  });
}

function statusCallCount(): number {
  return invokeMock.mock.calls.filter(([cmd]) => cmd === "remote_status").length;
}

beforeEach(() => {
  cleanup();
  invokeMock.mockReset();
  invokeMock.mockResolvedValue(undefined);
  vi.mocked(showToast).mockReset();
  setLoggedIn();
});

afterEach(() => {
  cleanup();
  resolveDraftLeave("continue");
  vi.useRealTimers();
});

describe("设备名编辑范围", () => {
  it("旧保存完成后保留较新的设备名输入，离开仍需确认且不会启用远程访问", async () => {
    mockBackend({ device_name: "original" });
    let finish!: () => void;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "remote_status") return Promise.resolve({ ...current });
      if (cmd === "remote_set_device_name") return new Promise<void>((resolve) => { finish = resolve; });
      return Promise.resolve(undefined);
    });
    render(<SettingsNavigationHarness><SettingsRemote /></SettingsNavigationHarness>);
    const input = screen.getByTestId("settings-remote-device-name");
    await waitFor(() => expect(input).toHaveValue("original"));
    fireEvent.change(input, { target: { value: "first" } });
    fireEvent.click(screen.getByTestId("settings-remote-device-name-save"));
    fireEvent.change(input, { target: { value: "second" } });
    await act(async () => fireEvent.click(screen.getByText("Leave editor")));
    expect(screen.queryByText("Destination reached")).toBeNull();
    await act(async () => { current = { ...current, device_name: "first" }; finish(); });
    expect(input).toHaveValue("second");
    fireEvent.click(screen.getByText("Leave editor"));
    expect(getDraftLeave()).not.toBeNull();
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "remote_enable")).toHaveLength(0);
  });
});

describe("SettingsRemote — 门禁与隐私文案", () => {
  it("opt-in 隐私明示与远程入口提示始终渲染", async () => {
    mockBackend();
    render(<SettingsRemote />);
    expect(screen.getByTestId("settings-remote-privacy-notice").textContent).toContain(
      "经 yunhou 服务器中转",
    );
    expect(screen.getByTestId("settings-remote-privacy-notice").textContent).toContain(
      "不落盘",
    );
    expect(screen.getByTestId("settings-remote-privacy-notice").textContent).toContain(
      "停止浏览器远程访问",
    );
    expect(screen.getByTestId("settings-remote-privacy-notice").textContent).toContain(
      "共享云中继",
    );
    expect(screen.getByTestId("settings-remote-web-hint").textContent).toContain(
      "远程控制",
    );
    await waitFor(() => expect(statusCallCount()).toBeGreaterThan(0));
  });

  it("未登录:开关禁用 + 登录引导", async () => {
    setLoggedOut();
    mockBackend();
    render(<SettingsRemote />);
    await waitFor(() => expect(statusCallCount()).toBeGreaterThan(0));
    expect(screen.getByTestId("settings-remote-login-hint")).toBeInTheDocument();
    expect(screen.getByTestId("settings-remote-enabled")).toBeDisabled();
  });

  it("已登录无付费:开关禁用 + 订阅引导", async () => {
    setLoggedIn({ plan: "trial", trial_expires_at: "2020-01-01T00:00:00Z" });
    mockBackend();
    render(<SettingsRemote />);
    await waitFor(() => expect(statusCallCount()).toBeGreaterThan(0));
    expect(screen.getByTestId("settings-remote-paid-hint")).toBeInTheDocument();
    expect(screen.getByTestId("settings-remote-enabled")).toBeDisabled();
  });
});

describe("SettingsRemote — enable / disable", () => {
  it("开启:调 remote_enable 后开关随状态刷新置位", async () => {
    mockBackend();
    render(<SettingsRemote />);
    const toggle = screen.getByTestId("settings-remote-enabled");
    await waitFor(() => expect(toggle).not.toBeDisabled());
    expect(toggle).not.toBeChecked();
    fireEvent.click(toggle);
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("remote_enable", undefined);
    });
    await waitFor(() => expect(toggle).toBeChecked());
  });

  it("entitlement 错误:友好文案 toast + 回滚 remote_disable + 开关复位", async () => {
    mockBackend();
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "remote_status") return Promise.resolve({ ...current });
      if (cmd === "remote_enable") {
        // 后端 enable 先落 enabled=true 再 fail-fast:被拒后意图仍在盘上,
        // UI 层必须显式 disable 回滚。
        current = { ...current, enabled: true };
        return Promise.reject(
          new Error("entitlement: subscription required (feature=remote)"),
        );
      }
      if (cmd === "remote_disable") {
        current = { ...current, enabled: false, running: false, transport: null };
        return Promise.resolve(undefined);
      }
      return Promise.resolve(undefined);
    });
    render(<SettingsRemote />);
    const toggle = screen.getByTestId("settings-remote-enabled");
    await waitFor(() => expect(toggle).not.toBeDisabled());
    fireEvent.click(toggle);
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("remote_disable", undefined);
    });
    // entitlement: 内部诊断格式不上屏,走 gate 友好文案
    expect(showToast).toHaveBeenCalledWith(
      "error",
      "该功能需要有效订阅,请到 设置 → 账户与订阅 升级",
    );
    await waitFor(() => expect(toggle).not.toBeChecked());
  });

  it("普通错误:enableFailed toast + 回滚 + 开关复位", async () => {
    mockBackend();
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "remote_status") return Promise.resolve({ ...current });
      if (cmd === "remote_enable") {
        current = { ...current, enabled: true };
        return Promise.reject(new Error("relay ticket 请求失败: boom"));
      }
      if (cmd === "remote_disable") {
        current = { ...current, enabled: false };
        return Promise.resolve(undefined);
      }
      return Promise.resolve(undefined);
    });
    render(<SettingsRemote />);
    const toggle = screen.getByTestId("settings-remote-enabled");
    await waitFor(() => expect(toggle).not.toBeDisabled());
    fireEvent.click(toggle);
    await waitFor(() => {
      expect(showToast).toHaveBeenCalledWith(
        "error",
        expect.stringContaining("启用失败"),
      );
    });
    await waitFor(() => expect(toggle).not.toBeChecked());
  });

  it("R1-8: 网关与供应商哨兵经 localizeChatError 本地化并回滚", async () => {
    for (const rejection of [
      "gateway_unavailable",
      new Error("chatgpt_subscription_unqualified"),
    ]) {
      vi.mocked(showToast).mockClear();
      mockBackend();
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "remote_status") return Promise.resolve({ ...current });
        if (cmd === "remote_enable") {
          current = { ...current, enabled: true };
          return Promise.reject(rejection);
        }
        if (cmd === "remote_disable") {
          current = { ...current, enabled: false };
          return Promise.resolve(undefined);
        }
        return Promise.resolve(undefined);
      });
      const { unmount } = render(<SettingsRemote />);
      const toggle = screen.getByTestId("settings-remote-enabled");
      await waitFor(() => expect(toggle).not.toBeDisabled());
      fireEvent.click(toggle);
      await waitFor(() => {
        expect(showToast).toHaveBeenCalledWith(
          "error",
          expect.stringContaining("启用失败"),
        );
      });
      const toastMsg = vi.mocked(showToast).mock.calls[0]?.[1] ?? "";
      if (rejection === "gateway_unavailable") {
        expect(toastMsg).toContain("网关");
        expect(toastMsg).not.toContain("gateway_unavailable");
      } else {
        expect(toastMsg).toContain("ChatGPT");
        expect(toastMsg).not.toContain("chatgpt_subscription_unqualified");
      }
      await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("remote_disable", undefined));
      await waitFor(() => expect(toggle).not.toBeChecked());
      unmount();
    }
  });

  it("关闭:调 remote_disable 后开关复位", async () => {
    mockBackend({ enabled: true, running: true, transport: "online" });
    render(<SettingsRemote />);
    const toggle = screen.getByTestId("settings-remote-enabled");
    await waitFor(() => expect(toggle).toBeChecked());
    fireEvent.click(toggle);
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("remote_disable", undefined);
    });
    await waitFor(() => expect(toggle).not.toBeChecked());
  });
});

describe("SettingsRemote — 状态轮询(fake timers,无墙钟断言)", () => {
  it("挂载即拉一次,之后按间隔轮询;卸载后停止", async () => {
    vi.useFakeTimers();
    mockBackend();
    const { unmount } = render(<SettingsRemote />);
    // 挂载 effect 的首次查询落定
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    const afterMount = statusCallCount();
    expect(afterMount).toBeGreaterThan(0);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(5000);
    });
    const after5s = statusCallCount();
    expect(after5s).toBeGreaterThan(afterMount);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(10000);
    });
    const after15s = statusCallCount();
    expect(after15s).toBeGreaterThan(after5s);

    unmount();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(20000);
    });
    expect(statusCallCount()).toBe(after15s);
  });
});

describe("SettingsRemote — 设备名编辑", () => {
  it("空名 / 超长:前端校验拦截,不发 invoke", async () => {
    mockBackend({ device_name: "我的 Mac" });
    render(<SettingsRemote />);
    const input = await screen.findByTestId("settings-remote-device-name");
    await waitFor(() => expect(input).toHaveValue("我的 Mac"));

    fireEvent.change(input, { target: { value: "   " } });
    fireEvent.click(screen.getByTestId("settings-remote-device-name-save"));
    expect(screen.getByTestId("settings-remote-device-name-error")).toBeInTheDocument();
    expect(invokeMock).not.toHaveBeenCalledWith(
      "remote_set_device_name",
      expect.anything(),
    );

    fireEvent.change(input, { target: { value: "x".repeat(65) } });
    fireEvent.click(screen.getByTestId("settings-remote-device-name-save"));
    expect(screen.getByTestId("settings-remote-device-name-error")).toBeInTheDocument();
    expect(invokeMock).not.toHaveBeenCalledWith(
      "remote_set_device_name",
      expect.anything(),
    );
  });

  it("控制字符:C0(BEL)与 C1(U+0085)都被前端校验拦截,不发 invoke", async () => {
    // Rust validate_device_name 用 char::is_control(),覆盖 C1(U+0080–009F);
    // 前端正则不收 C1 会放行到 Rust 被拒、原始错误上 toast。
    mockBackend({ device_name: "我的 Mac" });
    render(<SettingsRemote />);
    const input = await screen.findByTestId("settings-remote-device-name");
    await waitFor(() => expect(input).toHaveValue("我的 Mac"));

    for (const value of ["ab\u0007cd", "ab\u0085cd"]) {
      fireEvent.change(input, { target: { value } });
      fireEvent.click(screen.getByTestId("settings-remote-device-name-save"));
      expect(screen.getByTestId("settings-remote-device-name-error")).toBeInTheDocument();
      expect(invokeMock).not.toHaveBeenCalledWith(
        "remote_set_device_name",
        expect.anything(),
      );
      fireEvent.change(input, { target: { value: "我的 Mac" } });
    }
  });

  it("合法名:trim 后以 camelCase 顶层参数保存 + toast", async () => {
    mockBackend({ device_name: "我的 Mac" });
    render(<SettingsRemote />);
    const input = await screen.findByTestId("settings-remote-device-name");
    await waitFor(() => expect(input).toHaveValue("我的 Mac"));

    fireEvent.change(input, { target: { value: "  工作室 Mac  " } });
    fireEvent.click(screen.getByTestId("settings-remote-device-name-save"));
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("remote_set_device_name", {
        deviceName: "工作室 Mac",
      });
    });
    expect(showToast).toHaveBeenCalledWith(
      "info",
      expect.stringContaining("设备名已保存"),
    );
    expect(
      screen.queryByTestId("settings-remote-device-name-error"),
    ).not.toBeInTheDocument();
  });
});

describe("SettingsRemote — 状态区渲染", () => {
  it("运行中:transport / last_error / 相对时间;device_id 可复制", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText },
      configurable: true,
    });
    const nowSec = Math.floor(Date.now() / 1000);
    mockBackend({
      enabled: true,
      running: true,
      transport: "online",
      device_id: "01JTESTDEVICE0000000000000",
      device_name: "我的 Mac",
      last_error: "relay ticket: 签发限流(429),稍后重试",
      last_frame_at: nowSec - 120,
      last_inbound_at: null,
    });
    render(<SettingsRemote />);
    await waitFor(() =>
      expect(screen.getByTestId("settings-remote-status").textContent).toContain(
        "运行中",
      ),
    );
    expect(screen.getByTestId("settings-remote-transport").textContent).toContain(
      "已连接",
    );
    expect(screen.getByTestId("settings-remote-last-error").textContent).toContain(
      "签发限流",
    );
    expect(screen.getByTestId("settings-remote-last-frame").textContent).toContain(
      "2 分钟前",
    );
    expect(screen.getByTestId("settings-remote-last-inbound").textContent).toContain(
      "从未",
    );

    fireEvent.click(screen.getByTestId("settings-remote-device-id-copy"));
    await waitFor(() =>
      expect(writeText).toHaveBeenCalledWith("01JTESTDEVICE0000000000000"),
    );
  });

  it("未运行且无设备:不渲染 transport / 相对时间,device_id 显示占位", async () => {
    mockBackend();
    render(<SettingsRemote />);
    await waitFor(() =>
      expect(screen.getByTestId("settings-remote-status").textContent).toContain(
        "未启用",
      ),
    );
    expect(screen.getByTestId("settings-remote-relay-status").textContent).toContain(
      "未运行",
    );
    expect(screen.queryByTestId("settings-remote-transport")).not.toBeInTheDocument();
    expect(screen.queryByTestId("settings-remote-last-frame")).not.toBeInTheDocument();
    expect(screen.getByTestId("settings-remote-device-id-empty")).toBeInTheDocument();
  });

  it("PR #223 #25: 分离展示 SPA 入口状态与共享云中继状态（覆盖五种组合与英文 locale）", async () => {
    // 1. SPA 关 + 跨机协同开（relay 运行）：勾选框未勾选，SPA 状态为未启用（绝不显示运行中），共享中继由跨机协同保持运行，连接状态可见
    mockBackend({
      enabled: false,
      spa_enabled: false,
      peer_enabled: true,
      running: true,
      connected: true,
      status: "online",
      transport: "online",
      device_id: "01JPEERONLY00000000000000",
    });
    const r1 = render(<SettingsRemote />);
    await waitFor(() =>
      expect(screen.getByTestId("settings-remote-status").textContent).toBe(
        "浏览器远程访问（SPA）：○ 未启用",
      ),
    );
    expect(screen.getByTestId("settings-remote-enabled")).not.toBeChecked();
    expect(screen.getByTestId("settings-remote-status").textContent).not.toContain("运行中");
    expect(screen.getByTestId("settings-remote-relay-status").textContent).toBe(
      "共享云中继：● 运行中（由「跨机协同」保持连接）",
    );
    expect(screen.getByTestId("settings-remote-transport").textContent).toContain("已连接");
    expect(screen.getByTestId("settings-remote-last-frame")).toBeInTheDocument();
    r1.unmount();

    // 2. SPA 关 + 跨机协同关（relay 停机）
    mockBackend({
      enabled: false,
      spa_enabled: false,
      peer_enabled: false,
      running: false,
      connected: false,
      status: null,
      transport: null,
    });
    const r2 = render(<SettingsRemote />);
    await waitFor(() =>
      expect(screen.getByTestId("settings-remote-status").textContent).toBe(
        "浏览器远程访问（SPA）：○ 未启用",
      ),
    );
    expect(screen.getByTestId("settings-remote-enabled")).not.toBeChecked();
    expect(screen.getByTestId("settings-remote-relay-status").textContent).toBe(
      "共享云中继：○ 未运行",
    );
    expect(screen.queryByTestId("settings-remote-transport")).not.toBeInTheDocument();
    expect(screen.queryByTestId("settings-remote-last-frame")).not.toBeInTheDocument();
    r2.unmount();

    // 3. SPA 开 + 跨机协同开（relay 共用）
    mockBackend({
      enabled: true,
      spa_enabled: true,
      peer_enabled: true,
      running: true,
      connected: true,
      status: "online",
      transport: "online",
    });
    const r3 = render(<SettingsRemote />);
    await waitFor(() =>
      expect(screen.getByTestId("settings-remote-status").textContent).toBe(
        "浏览器远程访问（SPA）：● 运行中",
      ),
    );
    expect(screen.getByTestId("settings-remote-enabled")).toBeChecked();
    expect(screen.getByTestId("settings-remote-relay-status").textContent).toBe(
      "共享云中继：● 运行中（浏览器远程访问与「跨机协同」共用）",
    );
    expect(screen.getByTestId("settings-remote-transport").textContent).toContain("已连接");
    r3.unmount();

    // 4. SPA 开 + 跨机协同关（relay 仅 SPA 运行）
    mockBackend({
      enabled: true,
      spa_enabled: true,
      peer_enabled: false,
      running: true,
      connected: true,
      status: "online",
      transport: "online",
    });
    const r4 = render(<SettingsRemote />);
    await waitFor(() =>
      expect(screen.getByTestId("settings-remote-status").textContent).toBe(
        "浏览器远程访问（SPA）：● 运行中",
      ),
    );
    expect(screen.getByTestId("settings-remote-enabled")).toBeChecked();
    expect(screen.getByTestId("settings-remote-relay-status").textContent).toBe(
      "共享云中继：● 运行中",
    );
    r4.unmount();

    // 5. SPA 开 + relay 未运行（如鉴权失效停机）
    mockBackend({
      enabled: true,
      spa_enabled: true,
      peer_enabled: false,
      running: false,
      connected: false,
      status: null,
      transport: null,
    });
    const r5 = render(<SettingsRemote />);
    await waitFor(() =>
      expect(screen.getByTestId("settings-remote-status").textContent).toBe(
        "浏览器远程访问（SPA）：○ 已启用（中继未运行）",
      ),
    );
    expect(screen.getByTestId("settings-remote-enabled")).toBeChecked();
    expect(screen.getByTestId("settings-remote-relay-status").textContent).toBe(
      "共享云中继：○ 未运行",
    );
    expect(screen.queryByTestId("settings-remote-transport")).not.toBeInTheDocument();
    r5.unmount();

    // 6. 英文 locale 同步校验（SPA off + peer on）
    setTestLocale("en");
    try {
      mockBackend({
        enabled: false,
        spa_enabled: false,
        peer_enabled: true,
        running: true,
        connected: true,
        status: "online",
        transport: "online",
      });
      const rEn = render(<SettingsRemote />);
      await waitFor(() =>
        expect(screen.getByTestId("settings-remote-status").textContent).toBe(
          "Browser remote access (SPA): ○ Off",
        ),
      );
      expect(screen.getByTestId("settings-remote-relay-status").textContent).toBe(
        "Shared relay: ● Running (kept active by Cross-device)",
      );
      rEn.unmount();
    } finally {
      setTestLocale("zh-CN");
    }
  });

  it("复制设备 ID 后卸载组件会清理 setTimeout 定时器", async () => {
    const clearSpy = vi.spyOn(globalThis, "clearTimeout");
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText },
      configurable: true,
    });
    mockBackend({
      enabled: true,
      spa_enabled: true,
      running: true,
      status: "online",
      transport: "online",
      device_id: "01JTESTDEVICE0000000000000",
    });
    const { unmount } = render(<SettingsRemote />);
    const copyBtn = await screen.findByTestId("settings-remote-device-id-copy");
    await act(async () => {
      fireEvent.click(copyBtn);
      await Promise.resolve();
    });
    expect(copyBtn).toHaveTextContent("已复制");
    unmount();
    expect(clearSpy).toHaveBeenCalled();
    clearSpy.mockRestore();
  });
});
