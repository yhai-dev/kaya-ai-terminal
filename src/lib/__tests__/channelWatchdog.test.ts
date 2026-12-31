// IM 渠道看门狗(2026-09-06)单测。
//
// 背景:boot 拉起(startChannelWhenReadyOnce)与 auth 自愈
// (watchChannelAuthRecovery)只在特定时机跑一次;渠道之后死掉(WS 假死、
// panic)且 auth 无迁移时无人再拉起。startChannelWatchdog 周期性自检:
// 页面可见 + channelEnabled + auth settled + 已登录(snapshot 非 null,
// 2026-11-09 起 BYOK 全功能:expired / cancelled 也算,不看付费)+
// status.running === false + 无在途 start → startChannelWhenReadyOnce 自愈;
// 连续失败指数退避(60s×2^n,上限 10 分钟),失败记 app_log,恢复成功重置。
//
// invoke 由 test/setup.ts 全局 mock;auth store / useStore 是真 zustand;
// jsdom pretendToBeVisual 下 document.visibilityState === "visible"。
import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { invokeMock } from "../../test/setup";
import { useStore } from "../store";
import { useAuth, type EntitlementSnapshot } from "../auth";
import {
  startChannelWatchdog,
  startChannelWhenReadyOnce,
  __resetChannelWatchdogForTests,
} from "../channelClient";

function paidSnapshot(): EntitlementSnapshot {
  return {
    user_id: "usr_1",
    provider: "wechat",
    nickname: null,
    email: null,
    plan: "monthly",
    status: "active",
    has_access: true,
    trial_started_at: null,
    trial_expires_at: null,
    subscription_expires_at: new Date(Date.now() + 86400_000).toISOString(),
    verified_at: new Date().toISOString(),
  };
}

function channelStartCalls(): number {
  return invokeMock.mock.calls.filter((c) => c[0] === "channel_start").length;
}

function watchdogFailures(): number {
  return invokeMock.mock.calls.filter(
    (c) =>
      c[0] === "app_log_append" &&
      JSON.stringify(c[1]).includes("watchdog_start_failed"),
  ).length;
}

function watchdogRecoveries(): number {
  return invokeMock.mock.calls.filter(
    (c) =>
      c[0] === "app_log_append" &&
      JSON.stringify(c[1]).includes("watchdog_recovered"),
  ).length;
}

let stop: (() => void) | null = null;

beforeEach(() => {
  // 默认:付费已落定 + 渠道已启用 + 配置齐全(自检条件全开)。
  useAuth.setState({ snapshot: paidSnapshot(), settled: true });
  useStore.setState({
    channelEnabled: true,
    channelKind: "feishu",
    channelAppId: "cli_a1",
    channelAllowlist: ["ou_x"],
  });
});

afterEach(() => {
  stop?.();
  stop = null;
  __resetChannelWatchdogForTests();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("startChannelWatchdog(2026-09-06 渠道看门狗)", () => {
  it("已启用 + 已落定 + 付费 + 渠道未运行 → 安装即自检拉起一次", async () => {
    stop = startChannelWatchdog();
    await vi.waitFor(() => expect(channelStartCalls()).toBe(1));
  });

  it("渠道已在运行 → 不拉起(不打断健康连接上的在途 turn)", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_status") {
        return { running: true, kind: "feishu", last_error: null, mirror_target: true };
      }
      return undefined;
    });
    stop = startChannelWatchdog();
    await new Promise((r) => setTimeout(r, 10));
    expect(channelStartCalls()).toBe(0);
  });

  it("channelEnabled=false → 定时器不启动,tick 也无 invoke", async () => {
    useStore.setState({ channelEnabled: false });
    vi.useFakeTimers();
    stop = startChannelWatchdog();
    await vi.advanceTimersByTimeAsync(5 * 60_000);
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("未登录 → 不启动;登录后(store 订阅联动)自动开表自检", async () => {
    useAuth.setState({ snapshot: null });
    vi.useFakeTimers();
    stop = startChannelWatchdog();
    await vi.advanceTimersByTimeAsync(3 * 60_000);
    expect(channelStartCalls()).toBe(0);
    // 登录恢复(走 store 订阅联动 —— 与 analytics.ts 启停同款),无需等
    // watchChannelAuthRecovery 迁移。
    useAuth.setState({ snapshot: paidSnapshot(), settled: true });
    await vi.advanceTimersByTimeAsync(0);
    expect(channelStartCalls()).toBe(1);
  });

  // 2026-11-09(BYOK 全功能):expired 快照也是「已登录」,BYOK 路由看门狗
  // 照常自检(内置模型 + 无付费才是下一条的拦法)。
  it("已登录但订阅过期(expired)+ BYOK → 看门狗照常自检拉起", async () => {
    useAuth.setState({
      snapshot: { ...paidSnapshot(), status: "expired" },
      settled: true,
    });
    useStore.setState((s) => ({
      llm: { ...s.llm, provider: "openai-compatible" },
    }));
    stop = startChannelWatchdog();
    await vi.waitFor(() => expect(channelStartCalls()).toBe(1));
  });

  // 2026-11-09:与 hostTurn.checkAuthGate 同口径 —— 当前选中内置模型且
  // 无付费时,每 60s 的 start 必然被内置付费门拒绝,看门狗不得空转:
  // expired + 内置 provider(yunhou)→ 不启动;翻回有效订阅后自动开表。
  it("内置模型 + 订阅过期 → 不启动;恢复有效订阅后自动开表", async () => {
    useAuth.setState({
      snapshot: { ...paidSnapshot(), status: "expired" },
      settled: true,
    });
    useStore.setState((s) => ({ llm: { ...s.llm, provider: "yunhou" } }));
    vi.useFakeTimers();
    stop = startChannelWatchdog();
    await vi.advanceTimersByTimeAsync(3 * 60_000);
    expect(channelStartCalls()).toBe(0);
    // 续费(active 快照,store 订阅联动驱动重新评估,无需第二套恢复逻辑)。
    useAuth.setState({ snapshot: paidSnapshot() });
    await vi.advanceTimersByTimeAsync(0);
    expect(channelStartCalls()).toBe(1);
  });

  it("页面不可见时 tick 跳过,回 visible(visibilitychange)立即补一拍", async () => {
    const stub = vi
      .spyOn(document, "visibilityState", "get")
      .mockReturnValue("hidden");
    stop = startChannelWatchdog();
    await new Promise((r) => setTimeout(r, 10));
    expect(channelStartCalls()).toBe(0);
    stub.mockReturnValue("visible");
    document.dispatchEvent(new Event("visibilitychange"));
    await vi.waitFor(() => expect(channelStartCalls()).toBe(1));
  });

  it("与 boot 在途启动共享去重:tick 期间不双发 channel_start", async () => {
    let release: (() => void) | null = null;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_start") {
        await new Promise<void>((r) => {
          release = r;
        });
      }
      return undefined;
    });
    const bootAttempt = startChannelWhenReadyOnce();
    await vi.waitFor(() => expect(channelStartCalls()).toBe(1));
    stop = startChannelWatchdog(); // 安装即自检,但应撞在途去重
    await new Promise((r) => setTimeout(r, 10));
    expect(channelStartCalls()).toBe(1);
    release!();
    await expect(bootAttempt).resolves.toBe(true);
  });

  it("连续失败指数退避(60s→120s→240s),失败记 app_log,不弹 toast", async () => {
    vi.useFakeTimers();
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_start") throw new Error("network down");
      return undefined;
    });
    stop = startChannelWatchdog();
    await vi.advanceTimersByTimeAsync(0); // 安装即自检:第 1 次失败
    expect(channelStartCalls()).toBe(1);
    expect(watchdogFailures()).toBe(1);
    await vi.advanceTimersByTimeAsync(60_000); // +60s:第 2 次失败
    expect(channelStartCalls()).toBe(2);
    await vi.advanceTimersByTimeAsync(60_000); // 退避窗内(需 120s):不拉起
    expect(channelStartCalls()).toBe(2);
    await vi.advanceTimersByTimeAsync(60_000); // 累计 +120s:第 3 次失败
    expect(channelStartCalls()).toBe(3);
    expect(watchdogFailures()).toBe(3);
    await vi.advanceTimersByTimeAsync(180_000); // 退避窗内(需 240s):不拉起
    expect(channelStartCalls()).toBe(3);
    await vi.advanceTimersByTimeAsync(60_000); // 累计 +240s:第 4 次失败
    expect(channelStartCalls()).toBe(4);
  });

  it("恢复成功后重置退避并记 app_log;配置不齐(返回 false)不计失败", async () => {
    vi.useFakeTimers();
    let fail = true;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_start") {
        if (fail) throw new Error("network down");
      }
      return undefined;
    });
    stop = startChannelWatchdog();
    await vi.advanceTimersByTimeAsync(0); // 第 1 次失败(+60s 退避)
    expect(channelStartCalls()).toBe(1);
    fail = false;
    await vi.advanceTimersByTimeAsync(60_000); // 恢复成功
    expect(channelStartCalls()).toBe(2);
    expect(watchdogRecoveries()).toBe(1);
    // 渠道现在「活着」(status mock 默认 undefined = 未运行,下一轮 tick
    // 还会再拉起 —— 退避已重置,无退避窗,立即再试;这里验证的是失败后
    // 没有残留退避窗)。
    await vi.advanceTimersByTimeAsync(60_000);
    expect(channelStartCalls()).toBe(3);
    // 配置不齐:返回 false 不计失败、不记 app_log。
    useStore.setState({ channelAppId: "", channelAllowlist: [] });
    await vi.advanceTimersByTimeAsync(60_000);
    expect(channelStartCalls()).toBe(3); // 未发起 invoke
    expect(watchdogFailures()).toBe(1); // 仍只有最初那次
  });

  it("cleanup(stop)后不再自检;登出立即停表", async () => {
    vi.useFakeTimers();
    stop = startChannelWatchdog();
    await vi.advanceTimersByTimeAsync(0);
    expect(channelStartCalls()).toBe(1);
    // 登出 → 停表(snapshot null)。
    useAuth.setState({ snapshot: null });
    await vi.advanceTimersByTimeAsync(5 * 60_000);
    expect(channelStartCalls()).toBe(1);
    // 显式 stop → 彻底不再自检(即使条件重新满足)。
    stop();
    stop = null;
    useAuth.setState({ snapshot: paidSnapshot(), settled: true });
    await vi.advanceTimersByTimeAsync(5 * 60_000);
    expect(channelStartCalls()).toBe(1);
  });
});
