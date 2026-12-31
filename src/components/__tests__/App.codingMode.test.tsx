// App.tsx 顶栏 coding 模式开关测试(2026-08-17,从 Composer 迁入)。
// 开关是 icon-only 顶栏按钮:状态来自 store.codingMode,点击切到开时
// 主动回填当前等待(refreshCodingWatches,事件是转移触发的,已挂在
// 画面上的审批菜单不会再产生新事件)。

import { describe, it, expect, beforeEach, vi } from "vitest";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { render, fireEvent, screen, cleanup, act, waitFor } from "@testing-library/react";
import * as React from "react";
import { useStore } from "../../lib/store";
import { useAuth, type EntitlementSnapshot } from "../../lib/auth";

const refreshMock = vi.hoisted(() => vi.fn());
const syncChannelCodingModeMock = vi.hoisted(() => vi.fn());
vi.mock("../../lib/codingMode", () => ({
  handleCodingInteraction: vi.fn(),
  refreshCodingWatches: refreshMock,
  syncChannelCodingMode: syncChannelCodingModeMock,
  // 2026-09-17(E35):newChatSession 调 codingMode 的会话级清理,mock 需补导出
  clearCodingModeForNewSession: vi.fn(),
}));

// toast 断言(覆盖 setup.ts 的全局透传 mock)。
const showToastMock = vi.hoisted(() => vi.fn());
vi.mock("../../lib/toast", () => ({
  showToast: showToastMock,
  toast: {
    error: vi.fn(),
    warning: vi.fn(),
    info: vi.fn(),
  },
  dismissToast: vi.fn(),
  clearAllToasts: vi.fn(),
  subscribeToasts: vi.fn(() => () => {}),
}));

// 仿 ChatAuthGate.test.tsx 的 makeSnapshot:默认 trial 有效(付费可用),
// 用 overrides 造 expired 等非付费态。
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

// Task 5(2026-08-22):boot 自动拉起渠道用例。整模块替换(与本文件
// codingMode / llmClient 同款约定)—— App 只负责「何时调装配函数」,
// 装配 → args → invoke 的正确性由 tauri-wrappers.test.ts 对真实现的
// 单测覆盖,这里断言 boot 在启用时调用 startChannelFromStore 即可。
// (不能只覆写 channelStart 留真装配函数:vitest 模块 mock 替换的是
// 导出表,startChannelFromStore 内部闭包绑定的仍是真实 channelStart,
// mock 收不到调用。)
const startChannelFromStoreMock = vi.hoisted(() => vi.fn().mockResolvedValue(true));
const channelSetMirrorMock = vi.hoisted(() => vi.fn().mockResolvedValue(undefined));
vi.mock("../../lib/channelClient", () => ({
  channelStart: vi.fn(),
  channelStop: vi.fn(),
  channelStatus: vi.fn().mockResolvedValue({ running: false, kind: null, last_error: null, mirror_target: false }),
  channelSetCodingMode: vi.fn().mockResolvedValue(undefined),
  channelSetMirror: channelSetMirrorMock,
  startChannelFromStore: startChannelFromStoreMock,
  // B3(2026-08-26):boot 改调 startChannelWhenReady(等 auth settled +
  // entitlement 退避重试)。本文件只断言「boot 触发拉起」,等就绪/重试
  // 的语义由 channelBootStart.test.ts 对真实现单测 —— 这里复用同一
  // mock fn,既有断言(boot 调用次数/参数无关)不变。
  // 2026-08-29:boot 再走 startChannelWhenReadyOnce(与 auth 恢复自愈共享
  // 在途去重),mock 同步换名;watchChannelAuthRecovery 给 no-op 订阅即可
  // (自愈语义由 channelAuthRecovery.test.ts 对真实现单测)。
  startChannelWhenReadyOnce: startChannelFromStoreMock,
  watchChannelAuthRecovery: vi.fn(() => () => {}),
  // 2026-11-09:登录丢失处置(登出停 IM 渠道,不关 coding 模式)给 no-op
  // 订阅(处置语义由 channelAuthLoss.test.ts 对真实现单测)。
  watchChannelAuthLoss: vi.fn(() => () => {}),
  // boot 启动失败 catch 文案收口用;本文件不触发失败路径,给 no-op。
  channelStartErrorText: vi.fn(() => ""),
  // 2026-09-06:渠道看门狗给 no-op(60s 自检/退避语义由
  // channelWatchdog.test.ts 对真实现单测)。
  startChannelWatchdog: vi.fn(() => () => {}),
}));

// 与 App.layout.test.tsx 同一套 heavyweight 模块 mock(boot effect 不建真 PTY)。
vi.mock("../../lib/tauri", async () => {
  const actual = await vi.importActual<typeof import("../../lib/tauri")>(
    "../../lib/tauri",
  );
  return {
    ...actual,
    createShellSession: vi.fn().mockResolvedValue({ session_id: "fake-session" }),
    onShellOutput: vi.fn().mockResolvedValue(() => {}),
    onShellDebug: vi.fn().mockResolvedValue(() => {}),
    writeToShell: vi.fn().mockResolvedValue(undefined),
    resizeShell: vi.fn().mockResolvedValue(undefined),
    closeShellSession: vi.fn().mockResolvedValue(undefined),
    probeEnv: vi.fn().mockResolvedValue({}),
    validateDir: vi.fn().mockResolvedValue({ ok: true }),
    getHomeDir: vi.fn().mockResolvedValue("/Users/fake"),
  };
});

vi.mock("../../lib/reconnect", () => ({
  reconnectShell: vi.fn().mockResolvedValue({ ok: true }),
}));

vi.mock("../../lib/llmEventListener", () => ({
  registerLlmEventListener: vi.fn().mockResolvedValue(() => {}),
}));

vi.mock("../../lib/llmClient", () => ({
  llmLastPersistError: vi.fn().mockResolvedValue(null),
}));

vi.mock("../../lib/appInfo", () => ({
  getAppInfo: vi.fn().mockResolvedValue(null),
}));

vi.mock("../../lib/audit", () => ({
  recordEvent: vi.fn(),
}));

vi.mock("../../lib/cwdUtil", () => ({
  expandCwd: vi.fn().mockResolvedValue("/fake/cwd"),
  escapeForDoubleQuotedShell: vi.fn().mockReturnValue(""),
  resolveHome: vi.fn().mockResolvedValue(undefined),
}));

vi.mock("../../lib/llm", () => ({
  runAgent: vi.fn(async () => {}),
  stopAgent: vi.fn(async () => {}),
  buildJudgeModel: vi.fn(),
  judgeProviderOptions: vi.fn(),
  isLocalBaseUrl: () => false,
  // Task 3(2026-08-22):App.tsx boot 调用;mock 成 no-op 即可。
  startTaskSnapshotSync: vi.fn(),
  // Task 6(2026-09-24):App.tsx boot 调用;mock 成 no-op 即可。
  startPaneLabelsSync: vi.fn(),
}));

vi.mock("../Chat", () => ({
  Chat: () => <div data-testid="chat-stub" />,
}));
vi.mock("../AgentWorkspace", () => ({
  AgentWorkspace: ({ children }: { children: React.ReactNode }) => (
    <div data-testid="agent-workspace-stub">{children}</div>
  ),
}));
vi.mock("../TerminalPanelMulti", () => ({
  TerminalPanelMulti: () => <div data-testid="terminal-stub" />,
}));
vi.mock("../Settings", () => ({
  Settings: () => null,
}));
vi.mock("../StatusPill", () => ({
  StatusPill: () => <div data-testid="status-pill-stub" />,
}));
vi.mock("../NewSessionButton", () => ({
  NewSessionButton: () => <button data-testid="new-session-stub">+</button>,
}));
vi.mock("../Toast", () => ({
  ToastContainer: () => null,
}));
vi.mock("../LocaleProvider", () => ({
  LocaleProvider: ({ children }: { children: React.ReactNode }) => <>{children}</>,
}));

// F4(2026-09-02 review):boot 会跑到 initSchedules —— mock 掉真实调度器
// (60s tick / focus 监听 / 立即 due-check);生命周期由 schedules.test.ts
// 的 fake-timers 用例覆盖。
vi.mock("../../lib/schedules", () => ({
  initSchedules: vi.fn(() => () => {}),
}));

import App from "../../App";

describe("App 顶栏 — coding 模式开关", () => {
  beforeEach(() => {
    cleanup();
    refreshMock.mockClear();
    syncChannelCodingModeMock.mockClear();
    startChannelFromStoreMock.mockClear();
    startChannelFromStoreMock.mockResolvedValue(true);
    useStore.setState({
      viewMode: "split",
      lastActivePane: "chat",
      shellAlive: true,
      codingMode: false,
      channelMirrorEnabled: false,
    });
    // 既有用例都走「开启」方向,默认给已登录快照(trial active);
    // 门控用例自行覆写为 expired。
    useAuth.setState({
      settled: true,
      snapshot: makeSnapshot(),
      requestSettingsOpen: false,
    });
    showToastMock.mockClear();
  });

  async function flushBoot() {
    await act(async () => {});
  }

  it("Coding 在顶栏，新会话保留在聊天操作栏", async () => {
    render(<App />);
    await flushBoot();
    const right = document.querySelector(".app-topbar-right") as HTMLElement;
    const toggle = right.querySelector('[data-testid="coding-mode-toggle"]') as HTMLElement;
    expect(toggle).not.toBeNull();
    expect(screen.getByTestId("new-session-stub").closest(".chat-session-actions")).not.toBeNull();
  });

  it("aria-pressed 与激活 class 跟随 store.codingMode", async () => {
    useStore.setState({ codingMode: true });
    render(<App />);
    await flushBoot();
    const toggle = screen.getByTestId("coding-mode-toggle");
    expect(toggle).toHaveAttribute("aria-pressed", "true");
    expect(toggle.className).toContain("coding-mode-toggle--active");
  });

  it("点击切到开:setCodingMode(true) + 主动回填;切到关不回填", async () => {
    render(<App />);
    await flushBoot();
    const toggle = screen.getByTestId("coding-mode-toggle");
    fireEvent.click(toggle);
    expect(useStore.getState().codingMode).toBe(true);
    expect(refreshMock).toHaveBeenCalledTimes(1);
    fireEvent.click(toggle);
    expect(useStore.getState().codingMode).toBe(false);
    expect(refreshMock).toHaveBeenCalledTimes(1); // 关闭不触发回填
  });

  it("切换时同步渠道侧总闸", async () => {
    render(<App />);
    await flushBoot();
    fireEvent.click(screen.getByTestId("coding-mode-toggle"));
    await act(async () => {});
    expect(syncChannelCodingModeMock).toHaveBeenCalledWith(true);
  });

  it("已登录非付费(expired)点击 coding toggle → 置位(BYOK 全功能,2026-11-09)", async () => {
    useAuth.setState({
      settled: true,
      snapshot: makeSnapshot({
        plan: "yearly",
        status: "expired",
        trial_expires_at: null,
        subscription_expires_at: new Date(Date.now() - 86400000).toISOString(),
      }),
    });
    render(<App />);
    await flushBoot();
    fireEvent.click(screen.getByTestId("coding-mode-toggle"));
    expect(useStore.getState().codingMode).toBe(true);
    // 无订阅引导 toast、不弹 Settings。
    expect(showToastMock).not.toHaveBeenCalledWith(
      "warning",
      "Coding 模式需要有效订阅,请到 设置 → 账户 升级",
    );
    expect(useAuth.getState().requestSettingsOpen).toBe(false);
    // 关闭方向照常放行。
    fireEvent.click(screen.getByTestId("coding-mode-toggle"));
    expect(useStore.getState().codingMode).toBe(false);
  });

  // ── 2026-08-22 Task 5:boot 自动拉起此前启用过的 IM 渠道 ────────────────
  it("boot 时已启用且配置齐全的渠道被自动拉起", async () => {
    useStore.setState({
      channelEnabled: true,
      channelKind: "feishu",
      channelAppId: "cli_a1",
      channelAllowlist: ["ou_x"],
    });
    render(<App />);
    await flushBoot();
    // boot IIFE 前置多个 await,单次 act tick 不一定走到渠道拉起,
    // 按本文件 waitFor 风格轮询
    await waitFor(() => {
      expect(startChannelFromStoreMock).toHaveBeenCalled();
    });

    // 未启用 → 不拉起
    startChannelFromStoreMock.mockClear();
    useStore.setState({ channelEnabled: false });
    cleanup();
    render(<App />);
    await flushBoot();
    expect(startChannelFromStoreMock).not.toHaveBeenCalled();
  });

  it("boot 自动拉起失败不阻塞 boot(shellAlive 正常置位)", async () => {
    useStore.setState({
      channelEnabled: true,
      channelKind: "feishu",
      channelAppId: "cli_a1",
      channelAllowlist: ["ou_x"],
    });
    startChannelFromStoreMock.mockRejectedValueOnce(new Error("keychain missing"));
    render(<App />);
    await flushBoot();
    // boot 主链路完成:coding 开关仍可交互即视为未被打断
    expect(screen.getByTestId("coding-mode-toggle")).toBeTruthy();
  });

  it("Coding + chat-focused 同时展示 Agent 列表、Chat 与工作台，不做页面切换", async () => {
    useStore.setState({ codingMode: true, viewMode: "chat-focused" });
    render(<App />);
    await flushBoot();
    expect(screen.getByTestId("agent-workspace-stub")).toBeInTheDocument();
    expect(screen.getByTestId("chat-stub")).toBeInTheDocument();
    expect(screen.getByTestId("agents-sidebar")).toBeInTheDocument();
    expect(screen.queryByTestId("agent-workspace-open-chat-stub")).toBeNull();
    expect(screen.queryByTestId("agent-workspace-back")).toBeNull();
  });
});

// 2026-08-23: 顶栏镜像开关(镜像桌面聊天到飞书)—— coding 旁的一键
// 切换,与 Settings → IM 渠道的 checkbox 同一 store 字段。
// 2026-09-01 三态化:点击行为被 store.channelStatus(全局轮询缓存)
// 前置闸拦截 —— 渠道未运行/未绑定时点击不切换开关,只给引导 toast。
describe("App 顶栏 — 飞书镜像开关", () => {
  beforeEach(() => {
    cleanup();
    channelSetMirrorMock.mockClear();
    startChannelFromStoreMock.mockClear();
    startChannelFromStoreMock.mockResolvedValue(true);
    showToastMock.mockClear();
    useStore.setState({
      viewMode: "split",
      lastActivePane: "chat",
      shellAlive: true,
      codingMode: false,
      channelMirrorEnabled: false,
      // 三态前置闸的状态源:boot 的全局轮询会把 mocked channelStatus
      // (running:false) 写进来,各用例按需在 boot 后覆写。
      channelStatus: null,
      // 上一 describe 的 boot 拉起用例会把 channelEnabled 置 true,
      // 复位防泄漏 —— 否则 boot 走 startChannelWhenReadyOnce(与本
      // mock 同一 fn),「未绑定不拉起」断言会假失败。
      channelEnabled: false,
    });
  });

  async function flushBoot() {
    await act(async () => {});
  }

  // boot 后覆写渠道状态为「运行中 + 已绑定」(三态的可点击态)。
  async function markChannelRunningBound() {
    await act(async () => {
      useStore.getState().setChannelStatus({
        running: true,
        kind: "feishu",
        last_error: null,
        mirror_target: true,
        last_frame_at: null,
        last_inbound_at: null,
        dropped_not_allowlisted: 0,
      });
    });
  }

  it("镜像开关归属聊天操作栏且仍可操作", async () => {
    render(<App />);
    await flushBoot();
    const toggle = screen.getByTestId("mirror-toggle");
    expect(toggle.closest(".chat-session-actions")).not.toBeNull();
    expect(toggle.closest(".app-topbar")).toBeNull();
  });

  it("aria-pressed 与激活 class 跟随 store.channelMirrorEnabled", async () => {
    useStore.setState({ channelMirrorEnabled: true });
    render(<App />);
    await flushBoot();
    await markChannelRunningBound();
    const toggle = screen.getByTestId("mirror-toggle");
    expect(toggle).toHaveAttribute("aria-pressed", "true");
    expect(toggle.className).toContain("mirror-toggle--active");
  });

  it("点击翻转 store 并即时调 channelSetMirror 同步 Rust 侧标志", async () => {
    render(<App />);
    await flushBoot();
    // 2026-09-01 三态:只有「运行中 + 已绑定」才可点击切换
    await markChannelRunningBound();
    fireEvent.click(screen.getByTestId("mirror-toggle"));
    expect(useStore.getState().channelMirrorEnabled).toBe(true);
    expect(channelSetMirrorMock).toHaveBeenCalledWith(true);
    fireEvent.click(screen.getByTestId("mirror-toggle"));
    expect(useStore.getState().channelMirrorEnabled).toBe(false);
    expect(channelSetMirrorMock).toHaveBeenCalledWith(false);
  });

  it("渠道未运行时置灰:点击不切换开关,给引导 toast 并尝试拉起渠道", async () => {
    render(<App />);
    await flushBoot();
    await act(async () => {
      useStore.getState().setChannelStatus({
        running: false,
        kind: null,
        last_error: null,
        mirror_target: false,
        last_frame_at: null,
        last_inbound_at: null,
        dropped_not_allowlisted: 0,
      });
    });
    const toggle = screen.getByTestId("mirror-toggle");
    expect(toggle.className).toContain("mirror-toggle--disabled");
    expect(toggle).toHaveAttribute("aria-disabled", "true");
    fireEvent.click(toggle);
    expect(useStore.getState().channelMirrorEnabled).toBe(false);
    expect(channelSetMirrorMock).not.toHaveBeenCalled();
    expect(showToastMock).toHaveBeenCalledWith("info", "渠道未连接,正在尝试启动…");
    expect(startChannelFromStoreMock).toHaveBeenCalled();
  });

  it("运行中但未绑定镜像目标时置灰:点击不切换开关,给绑定引导", async () => {
    render(<App />);
    await flushBoot();
    await act(async () => {
      useStore.getState().setChannelStatus({
        running: true,
        kind: "feishu",
        last_error: null,
        mirror_target: false,
        last_frame_at: null,
        last_inbound_at: null,
        dropped_not_allowlisted: 0,
      });
    });
    const toggle = screen.getByTestId("mirror-toggle");
    expect(toggle.className).toContain("mirror-toggle--disabled");
    fireEvent.click(toggle);
    expect(useStore.getState().channelMirrorEnabled).toBe(false);
    expect(channelSetMirrorMock).not.toHaveBeenCalled();
    expect(startChannelFromStoreMock).not.toHaveBeenCalled();
    expect(showToastMock).toHaveBeenCalledWith(
      "info",
      "镜像目标未绑定:请先在飞书中给 bot 发一条消息,建立镜像绑定",
    );
  });
});

// 2026-08-17 实测修复回归锁:激活态 CSS 曾被 .ghost-btn 静默覆盖 ——
// 按钮同时带 ghost-btn + coding-mode-toggle 两个类,.coding-mode-toggle--active
// 与 .ghost-btn 特异性同为 (0,1,0) 但定义在**之前**,源码顺序后者赢,
// background/color/border 全被盖掉,点击切换毫无视觉反馈(用户报
// 「coding icon 点击没有任何作用」)。组件测试只能断言 class 翻转,
// 断言不了 computed style(jsdom 不加载样式表),所以直接锁 CSS 源码:
// 激活规则必须用链式选择器(0,2,0)压过 .ghost-btn(0,1,0),与顺序无关。
const APP_CSS = readFileSync(resolve(__dirname, "../../App.css"), "utf8").replace(
  /\/\*[\s\S]*?\*\//g,
  "",
);

describe("coding 模式开关 — 激活态 CSS 特异性锁", () => {
  it("激活态用链式选择器,压过后定义的 .ghost-btn", () => {
    expect(APP_CSS).toContain(".coding-mode-toggle.coding-mode-toggle--active {");
    expect(APP_CSS).toContain(
      ".coding-mode-toggle.coding-mode-toggle--active:hover:not(:disabled)",
    );
    // 仅按钮自身的裸规则会退回相同特异性；子元素规则不参与该竞争。
    expect(APP_CSS).not.toMatch(/^\s*\.coding-mode-toggle--active\s*\{/m);
  });

  it("镜像开关(2026-08-23)激活态同样用链式选择器", () => {
    expect(APP_CSS).toContain(".mirror-toggle.mirror-toggle--active {");
    expect(APP_CSS).toContain(
      ".mirror-toggle.mirror-toggle--active:hover:not(:disabled)",
    );
    expect(APP_CSS).not.toMatch(/^\s*\.mirror-toggle--active/m);
  });
});
