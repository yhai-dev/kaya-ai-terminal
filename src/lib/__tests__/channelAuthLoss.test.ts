// IM 渠道登录丢失处置(2026-09-06 建立为付费丢失处置,2026-11-09 收敛为
// 登录丢失)单测。
//
// 与 watchChannelAuthRecovery(「未登录 → 登录」自愈拉起)对偶:
// watchChannelAuthLoss 订阅 useAuth 的「已登录(snapshot 非 null)→
// 登出(snapshot=null)」迁移,迁移时:
// - 停运行中的 IM 渠道(fail closed;Rust 侧另有 60s 登录看门狗
//   spawn_channel_login_watchdog 硬兜底,这里是即时 UX 层);
// - **不关 coding 模式、不看订阅状态**(BYOK 全功能:订阅 expired /
//   cancelled 不算丢失,渠道继续跑);
// - channelEnabled 保留(重新登录后 watchChannelAuthRecovery 自动重连)。
//
// invoke 由 test/setup.ts 全局 mock;auth store / useStore 是真 zustand;
// toast 本文件内 mock(info 级在全局 mock 里不记录)。
import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { invokeMock } from "../../test/setup";
import { useStore } from "../store";
import { useAuth, type EntitlementSnapshot } from "../auth";

vi.mock("../toast", () => ({
  showToast: vi.fn(),
}));

import { watchChannelAuthLoss } from "../channelClient";
import { showToast } from "../toast";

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

function expiredSnapshot(): EntitlementSnapshot {
  return { ...paidSnapshot(), status: "expired" };
}

function callsOf(cmd: string) {
  return invokeMock.mock.calls.filter((c) => c[0] === cmd);
}

/** 处置是 subscribe 回调里 fire-and-forget 的异步链;等若干宏任务拍让它落定。 */
async function flush(): Promise<void> {
  for (let i = 0; i < 6; i++) {
    await new Promise((r) => setTimeout(r, 0));
  }
}

let unwatch: (() => void) | null = null;

beforeEach(() => {
  invokeMock.mockClear();
  vi.mocked(showToast).mockClear();
  useAuth.setState({ snapshot: paidSnapshot(), settled: true });
  useStore.setState({
    channelEnabled: true,
    codingMode: true,
  });
  // 默认渠道在运行。
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === "channel_status") {
      return {
        running: true,
        kind: "feishu",
        last_error: null,
        mirror_target: true,
        last_frame_at: null,
        last_inbound_at: null,
        dropped_not_allowlisted: 0,
      };
    }
    return undefined;
  });
});

afterEach(() => {
  unwatch?.();
  unwatch = null;
});

describe("watchChannelAuthLoss", () => {
  it("「已登录 → 登出(snapshot=null)」迁移:停渠道 + toast 告知,coding 模式保留", async () => {
    unwatch = watchChannelAuthLoss();
    useAuth.setState({ snapshot: null });
    await flush();

    expect(callsOf("channel_stop")).toHaveLength(1);
    // coding 总闸:BYOK 全功能,登录丢失不触碰(登出也无需因付费原因关 coding)。
    expect(useStore.getState().codingMode).toBe(true);
    expect(callsOf("channel_set_coding_mode")).toHaveLength(0);
    // 一条 info toast:渠道已停(登录失效文案)。
    const texts = vi.mocked(showToast).mock.calls.map((c) => c[1]);
    expect(texts.some((t) => t.includes("IM 渠道已自动停止"))).toBe(true);
    // app_log 留痕。
    expect(
      callsOf("app_log_append").some((c) =>
        JSON.stringify(c[1]).includes("auth_loss_teardown"),
      ),
    ).toBe(true);
    // channelEnabled 保留:重新登录后 auth 恢复自愈会自动重连。
    expect(useStore.getState().channelEnabled).toBe(true);
  });

  // 2026-11-09(BYOK 全功能)核心矩阵:订阅过期 / 取消不是登录丢失,
  // 渠道继续跑、coding 不动。
  it("「active → expired」迁移:零 stop、零 coding 关闭、零 toast", async () => {
    unwatch = watchChannelAuthLoss();
    useAuth.setState({ snapshot: expiredSnapshot() });
    await flush();

    expect(callsOf("channel_stop")).toHaveLength(0);
    expect(useStore.getState().codingMode).toBe(true);
    expect(showToast).not.toHaveBeenCalled();
    expect(
      callsOf("app_log_append").some((c) =>
        JSON.stringify(c[1]).includes("auth_loss_teardown"),
      ),
    ).toBe(false);
  });

  it("「active → cancelled」迁移:同样零处置(非登录丢失)", async () => {
    unwatch = watchChannelAuthLoss();
    useAuth.setState({ snapshot: { ...paidSnapshot(), status: "cancelled" } });
    await flush();

    expect(callsOf("channel_stop")).toHaveLength(0);
    expect(useStore.getState().codingMode).toBe(true);
  });

  // 自然到期形态:prev 快照 status=active 但 expires_at 已过,后台刷新
  // 写入 expired 新快照 —— 仍是「已登录 → 已登录」,不算登录丢失。
  it("自然到期(prev active 但已过期 → expired 快照):不停渠道", async () => {
    useAuth.setState({
      snapshot: {
        ...paidSnapshot(),
        subscription_expires_at: new Date(Date.now() - 3600_000).toISOString(),
      },
    });
    unwatch = watchChannelAuthLoss();
    useAuth.setState({ snapshot: expiredSnapshot() });
    await flush();

    expect(callsOf("channel_stop")).toHaveLength(0);
    expect(useStore.getState().codingMode).toBe(true);
  });

  it("渠道未运行:登出也不发 channel_stop(无可停),静默不 toast", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_status") {
        return { running: false, kind: null, last_error: null, mirror_target: false };
      }
      return undefined;
    });
    unwatch = watchChannelAuthLoss();
    useAuth.setState({ snapshot: null });
    await flush();

    expect(callsOf("channel_stop")).toHaveLength(0);
    expect(showToast).not.toHaveBeenCalled();
    expect(
      callsOf("app_log_append").some((c) =>
        JSON.stringify(c[1]).includes("auth_loss_teardown"),
      ),
    ).toBe(false);
  });

  it("「无 → 有」/「无 → 无」迁移:不触发(只认 已登录→登出)", async () => {
    // 从未登录态开始:安装 watcher 前的 null → null / null → 有 都不算
    // 「已登录 → 登出」迁移。
    useAuth.setState({ snapshot: null });
    unwatch = watchChannelAuthLoss();
    // 无 → 无(entitlement 刷新失败等造成的 null 重写)。
    useAuth.setState({ snapshot: null });
    await flush();
    expect(callsOf("channel_stop")).toHaveLength(0);
    // 无 → 有(恢复方向,由 watchChannelAuthRecovery 管)。
    useAuth.setState({ snapshot: paidSnapshot() });
    await flush();
    expect(callsOf("channel_stop")).toHaveLength(0);
  });

  it("channel_status 查询失败:不崩溃(Rust 登录看门狗兜底停渠道)", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_status") throw new Error("ipc broken");
      return undefined;
    });
    unwatch = watchChannelAuthLoss();
    useAuth.setState({ snapshot: null });
    await flush();

    expect(callsOf("channel_stop")).toHaveLength(0);
    expect(useStore.getState().codingMode).toBe(true);
  });

  it("unsubscribe 后迁移不再触发(cleanup 语义)", async () => {
    unwatch = watchChannelAuthLoss();
    unwatch();
    unwatch = null;
    useAuth.setState({ snapshot: null });
    await flush();
    expect(callsOf("channel_stop")).toHaveLength(0);
    expect(useStore.getState().codingMode).toBe(true);
  });
});
