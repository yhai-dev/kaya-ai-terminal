// B3(2026-08-26):boot 自动拉起 startChannelWhenReady 单测。
//
// 背景:boot 拉起(App.tsx)与 entitlement 异步拉取(auth_tauri.rs
// spawn_initial_entitlement_fetch)竞态 —— snapshot=None 时 Rust 登录门
// 返回 "entitlement: not logged in" 拒绝,旧路径只 toast 一次不重试,
// 冷启动渠道静默没起来。新语义:先等 useAuth.settled(10s 超时兜底),
// entitlement 门禁类失败(以 `entitlement:` 前缀识别,与 auth_tauri.rs
// 文案契约)按 2s/5s/10s 退避重试 3 次,其余错误不重试,配置不齐
// (返回 false)静默跳过;支持 AbortSignal 取消。
//
// invoke 由 test/setup.ts 全局 mock;auth store / useStore 是真 zustand。
import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { invokeMock } from "../../test/setup";
import { useStore } from "../store";
import { useAuth } from "../auth";
import { startChannelWhenReady } from "../channelClient";

function channelStartCalls(): number {
  return invokeMock.mock.calls.filter((c) => c[0] === "channel_start").length;
}

beforeEach(() => {
  // 默认:auth 已落定 + 渠道配置齐全(feishu 五件套)。
  useAuth.setState({ settled: true });
  useStore.setState({
    channelKind: "feishu",
    channelAppId: "cli_a1",
    channelAllowlist: ["ou_x"],
  });
});

afterEach(() => {
  vi.useRealTimers();
});

describe("channel_start 库 provider 路由(Phase 3 Task 5)", () => {
  it("active profile 是 v2 compound id → provider_id 上 wire,api_key / base_url 省略", async () => {
    const before = useStore.getState();
    const profilesBefore = before.modelProfiles;
    const activeBefore = before.activeModelId;
    try {
      useStore.setState({
        llm: {
          ...before.llm,
          provider: "openai-compatible",
          model: "kimi-for-coding",
          apiKey: "sk-must-not-leave",
          baseUrl: "https://must-not-leave.example/v1",
        },
        modelProfiles: [
          {
            id: "p_00000001:kimi-for-coding",
            kind: "byok",
            name: "Kimi",
            baseUrl: "https://api.kimi.com/coding/v1",
            model: "kimi-for-coding",
            reasoningModel: "",
            thinking: false,
            maxContextMessages: 50,
          },
        ],
        activeModelId: "p_00000001:kimi-for-coding",
      });
      await expect(startChannelWhenReady()).resolves.toBe(true);
      const call = invokeMock.mock.calls.find((c) => c[0] === "channel_start");
      const args = (call?.[1] as { args: Record<string, unknown> }).args;
      expect(args.provider_id).toBe("p_00000001");
      expect(args.api_key).toBeUndefined();
      expect(args.base_url).toBeUndefined();
      expect(JSON.stringify(args)).not.toContain("sk-must-not-leave");
    } finally {
      useStore.setState({
        llm: before.llm,
        modelProfiles: profilesBefore,
        activeModelId: activeBefore,
      });
    }
  });

  it("legacy 裸 id → 形状与 Task 5 之前逐字一致(api_key / base_url 照发,无 provider_id)", async () => {
    const before = useStore.getState();
    try {
      useStore.setState({
        llm: {
          ...before.llm,
          provider: "openai-compatible",
          model: "deepseek-v4-flash",
          apiKey: "sk-legacy",
          baseUrl: "https://api.deepseek.com/v1",
        },
        modelProfiles: [
          {
            id: "m_abc12345",
            kind: "byok",
            name: "Legacy",
            baseUrl: "https://api.deepseek.com/v1",
            model: "deepseek-v4-flash",
            reasoningModel: "",
            thinking: false,
            maxContextMessages: 50,
          },
        ],
        activeModelId: "m_abc12345",
      });
      await expect(startChannelWhenReady()).resolves.toBe(true);
      const call = invokeMock.mock.calls.find((c) => c[0] === "channel_start");
      const args = (call?.[1] as { args: Record<string, unknown> }).args;
      expect(args.api_key).toBe("sk-legacy");
      expect(args.base_url).toBe("https://api.deepseek.com/v1");
      expect("provider_id" in args).toBe(false);
    } finally {
      useStore.setState({
        llm: before.llm,
        modelProfiles: before.modelProfiles,
        activeModelId: before.activeModelId,
      });
    }
  });
});

describe("startChannelWhenReady (B3)", () => {
  it("已 settled 且配置齐全 → 立即启动一次成功", async () => {
    await expect(startChannelWhenReady()).resolves.toBe(true);
    expect(channelStartCalls()).toBe(1);
  });

  it("未 settled 时先等待;settled 翻 true 后才发起启动", async () => {
    useAuth.setState({ settled: false });
    const p = startChannelWhenReady();
    // flush microtask + 一拍宏任务:确认仍在等 settled,未发起 invoke。
    await new Promise((r) => setTimeout(r, 0));
    expect(channelStartCalls()).toBe(0);
    useAuth.setState({ settled: true });
    await expect(p).resolves.toBe(true);
    expect(channelStartCalls()).toBe(1);
  });

  it("entitlement 失败按 2s/5s 退避重试,第 3 次成功后 resolve true", async () => {
    vi.useFakeTimers();
    let calls = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_start") {
        calls += 1;
        // 与 auth_tauri.rs 两级门禁文案一致:"entitlement: not logged in"
        if (calls <= 2) throw new Error("entitlement: not logged in");
      }
      return undefined;
    });
    const p = startChannelWhenReady();
    await vi.advanceTimersByTimeAsync(0); // 首次尝试(settled 已 true)
    expect(calls).toBe(1);
    await vi.advanceTimersByTimeAsync(2_000); // 第一次退避
    expect(calls).toBe(2);
    await vi.advanceTimersByTimeAsync(5_000); // 第二次退避
    expect(calls).toBe(3);
    await expect(p).resolves.toBe(true);
  });

  it("3 次重试耗尽后 reject(首次 + 3 次退避,共 4 次调用)", async () => {
    vi.useFakeTimers();
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_start") {
        throw new Error("entitlement: subscription required (feature=builtin_chat)");
      }
      return undefined;
    });
    const p = startChannelWhenReady();
    const assertion = expect(p).rejects.toThrow(/entitlement/);
    await vi.advanceTimersByTimeAsync(0);
    await vi.advanceTimersByTimeAsync(2_000);
    await vi.advanceTimersByTimeAsync(5_000);
    await vi.advanceTimersByTimeAsync(10_000);
    await assertion;
    expect(channelStartCalls()).toBe(4);
  });

  it("非 entitlement 类错误(keychain/网络)不重试,直接抛出", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_start") throw new Error("keychain missing");
      return undefined;
    });
    await expect(startChannelWhenReady()).rejects.toThrow("keychain missing");
    expect(channelStartCalls()).toBe(1);
  });

  it("entitlement 前缀严格匹配:不含前缀的文案不重试", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_start") {
        throw new Error("some entitlementless failure");
      }
      return undefined;
    });
    await expect(startChannelWhenReady()).rejects.toThrow(
      "some entitlementless failure",
    );
    expect(channelStartCalls()).toBe(1);
  });

  it("AbortSignal 可在等待期间取消,返回 false 且不抛错", async () => {
    useAuth.setState({ settled: false });
    const controller = new AbortController();
    const p = startChannelWhenReady(controller.signal);
    // 先让它等 settled
    await new Promise((r) => setTimeout(r, 0));
    expect(channelStartCalls()).toBe(0);
    controller.abort();
    await expect(p).resolves.toBe(false);
    expect(channelStartCalls()).toBe(0);
  });

  it("AbortSignal 可在重试间隔中取消,不再继续 invoke", async () => {
    vi.useFakeTimers();
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_start") {
        throw new Error("entitlement: not logged in");
      }
      return undefined;
    });
    const controller = new AbortController();
    const p = startChannelWhenReady(controller.signal);
    await vi.advanceTimersByTimeAsync(0); // 首次尝试
    expect(channelStartCalls()).toBe(1);
    controller.abort();
    await vi.advanceTimersByTimeAsync(2_000);
    await vi.advanceTimersByTimeAsync(5_000);
    await vi.advanceTimersByTimeAsync(10_000);
    await expect(p).resolves.toBe(false);
    // 取消后不应再有额外 invoke
    expect(channelStartCalls()).toBe(1);
  });

  it("配置不齐返回 false:不 invoke、不重试、不抛错(静默跳过)", async () => {
    useStore.setState({ channelAppId: "", channelAllowlist: [] });
    await expect(startChannelWhenReady()).resolves.toBe(false);
    expect(invokeMock).not.toHaveBeenCalled();
  });
});
