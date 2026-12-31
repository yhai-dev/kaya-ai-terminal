// IM 渠道 auth 恢复自愈(2026-08-29)单测。
//
// 背景:boot 自动拉起只在启动时跑一次,entitlement 退避(2s/5s/10s)耗尽后
// 没有任何「登录态恢复 → 重新拉起」的路径 —— boot 恰逢未登录时渠道整天离线,
// 只能手动进 Settings 点启动。watchChannelAuthRecovery 订阅 useAuth 的
// 「未登录(snapshot=null)→ 已登录(snapshot 非 null)」迁移(2026-11-09:
// BYOK 全功能,只看登录,不按付费判定),迁移时 channelEnabled=true 且渠道
// 未运行则自动重走 startChannelWhenReadyOnce(与 boot 共享在途去重)。
//
// invoke 由 test/setup.ts 全局 mock;auth store / useStore 是真 zustand。
import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { invokeMock } from "../../test/setup";
import { useStore } from "../store";
import { snapshotHasPaidAccess, useAuth, type EntitlementSnapshot } from "../auth";
import {
  startChannelWhenReadyOnce,
  watchChannelAuthRecovery,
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

function channelStatusCalls(): number {
  return invokeMock.mock.calls.filter((c) => c[0] === "channel_status").length;
}

function appLogRecoveryFailures(): number {
  return invokeMock.mock.calls.filter(
    (c) =>
      c[0] === "app_log_append" &&
      JSON.stringify(c[1]).includes("auth_recovery_start_failed"),
  ).length;
}

/** 自愈是 subscribe 回调里 fire-and-forget 的异步链;等若干宏任务拍让它落定。 */
async function flushHeal(): Promise<void> {
  for (let i = 0; i < 5; i++) {
    await new Promise((r) => setTimeout(r, 0));
  }
}

let unwatch: (() => void) | null = null;

beforeEach(() => {
  // 默认:未登录(snapshot null)+ 已 settled + 渠道配置齐全 + 已启用。
  useAuth.setState({ snapshot: null, settled: true });
  useStore.setState({
    channelEnabled: true,
    channelKind: "feishu",
    channelAppId: "cli_a1",
    channelAllowlist: ["ou_x"],
  });
});

afterEach(() => {
  unwatch?.();
  unwatch = null;
  vi.useRealTimers();
});

describe("snapshotHasPaidAccess", () => {
  it("null / 非 active / 已过期 → false;有效订阅 → true", () => {
    expect(snapshotHasPaidAccess(null)).toBe(false);
    expect(snapshotHasPaidAccess(paidSnapshot())).toBe(true);
    expect(
      snapshotHasPaidAccess({ ...paidSnapshot(), status: "expired" }),
    ).toBe(false);
    expect(
      snapshotHasPaidAccess({
        ...paidSnapshot(),
        subscription_expires_at: new Date(Date.now() - 1000).toISOString(),
      }),
    ).toBe(false);
    // trial 在有效期内也算付费级(与 Rust has_paid_access 一致)。
    expect(
      snapshotHasPaidAccess({
        ...paidSnapshot(),
        plan: "trial",
        subscription_expires_at: null,
        trial_expires_at: new Date(Date.now() + 86400_000).toISOString(),
      }),
    ).toBe(true);
  });
});

describe("watchChannelAuthRecovery", () => {
  it("「未登录 → 登录」迁移 + 已启用 + 未运行 → 自动拉起一次", async () => {
    unwatch = watchChannelAuthRecovery();
    useAuth.setState({ snapshot: paidSnapshot(), settled: true });
    await vi.waitFor(() => expect(channelStartCalls()).toBe(1));
  });

  // 2026-11-09(BYOK 全功能):登录恢复只看 snapshot  null → 非 null,
  // 新快照是 expired(订阅过期)也一样拉起。
  it("「未登录 → 登录(expired 快照)」迁移 → 同样自动拉起", async () => {
    unwatch = watchChannelAuthRecovery();
    useAuth.setState({
      snapshot: { ...paidSnapshot(), status: "expired" },
      settled: true,
    });
    await vi.waitFor(() => expect(channelStartCalls()).toBe(1));
  });

  // 2026-11-09:恢复不再由付费迁移触发 —— expired → active(续费)不是
  // 登录迁移,不得拉起。
  it("「expired → active(续费,无登出)」迁移 → 不触发", async () => {
    useAuth.setState({
      snapshot: { ...paidSnapshot(), status: "expired" },
      settled: true,
    });
    unwatch = watchChannelAuthRecovery();
    useAuth.setState({ snapshot: paidSnapshot() });
    await flushHeal();
    expect(channelStartCalls()).toBe(0);
  });

  it("渠道已在运行 → 不重启(不打断健康连接上的在途 turn)", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_status") {
        return { running: true, kind: "feishu", last_error: null, mirror_target: true };
      }
      return undefined;
    });
    unwatch = watchChannelAuthRecovery();
    useAuth.setState({ snapshot: paidSnapshot(), settled: true });
    await flushHeal();
    expect(channelStatusCalls()).toBe(1);
    expect(channelStartCalls()).toBe(0);
  });

  it("channelEnabled=false → 不启动(连状态都不查)", async () => {
    useStore.setState({ channelEnabled: false });
    unwatch = watchChannelAuthRecovery();
    useAuth.setState({ snapshot: paidSnapshot(), settled: true });
    await flushHeal();
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("paid→paid 的周期 entitlement 刷新(无迁移)→ 不触发", async () => {
    useAuth.setState({ snapshot: paidSnapshot(), settled: true });
    unwatch = watchChannelAuthRecovery();
    // 订阅建立后再来一次内容不同的 paid snapshot(1h tick / focus 补刷语义)。
    useAuth.setState({
      snapshot: { ...paidSnapshot(), verified_at: new Date().toISOString() },
    });
    await flushHeal();
    expect(channelStartCalls()).toBe(0);
  });

  it("「有 → 无 → 有」的登出再登录会再次触发自愈(登录迁移)", async () => {
    unwatch = watchChannelAuthRecovery();
    useAuth.setState({ snapshot: paidSnapshot(), settled: true });
    await vi.waitFor(() => expect(channelStartCalls()).toBe(1));
    useAuth.setState({ snapshot: null });
    useAuth.setState({ snapshot: paidSnapshot() });
    await vi.waitFor(() => expect(channelStartCalls()).toBe(2));
  });

  it("启动失败(非 entitlement)被吞掉、不抛出,并写 app_log 留痕", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_start") throw new Error("network down");
      return undefined;
    });
    unwatch = watchChannelAuthRecovery();
    useAuth.setState({ snapshot: paidSnapshot(), settled: true });
    await vi.waitFor(() => expect(appLogRecoveryFailures()).toBe(1));
    expect(channelStartCalls()).toBe(1);
  });

  it("channel_status 查询失败不阻断自愈(照旧发起 channel_start)", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_status") throw new Error("ipc broken");
      return undefined;
    });
    unwatch = watchChannelAuthRecovery();
    useAuth.setState({ snapshot: paidSnapshot(), settled: true });
    await vi.waitFor(() => expect(channelStartCalls()).toBe(1));
  });

  it("unsubscribe 后迁移不再触发(cleanup 语义)", async () => {
    unwatch = watchChannelAuthRecovery();
    unwatch();
    unwatch = null;
    useAuth.setState({ snapshot: paidSnapshot(), settled: true });
    await flushHeal();
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("与在途启动(boot)共享去重:迁移触发不双发 channel_start", async () => {
    // 模拟 boot 的在途启动:channel_start 挂起不返回。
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
    // 等 boot 尝试真正进到 invoke。
    await vi.waitFor(() => expect(channelStartCalls()).toBe(1));
    // 在途期间 auth 恢复迁移触发自愈 —— 应共享在途 Promise,不再 invoke。
    unwatch = watchChannelAuthRecovery();
    useAuth.setState({ snapshot: paidSnapshot(), settled: true });
    await flushHeal();
    expect(channelStartCalls()).toBe(1);
    release!();
    await expect(bootAttempt).resolves.toBe(true);
  });
});

describe("startChannelWhenReadyOnce", () => {
  it("并发调用共享同一在途 Promise;落定后下一次调用重新发起", async () => {
    const [a, b] = [startChannelWhenReadyOnce(), startChannelWhenReadyOnce()];
    await expect(a).resolves.toBe(true);
    await expect(b).resolves.toBe(true);
    expect(channelStartCalls()).toBe(1);
    // 第一次已落定,再次调用是新一轮。
    await expect(startChannelWhenReadyOnce()).resolves.toBe(true);
    expect(channelStartCalls()).toBe(2);
  });
});
