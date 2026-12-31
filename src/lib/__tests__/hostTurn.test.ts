// 2026-10-10(感知底座 spec §6):hostTurn 公共闸序原语测试 —— 冷却 /
// apiKey / auth 三闸 / busy 两策略;冷却记账点在全闸通过之后。
import { beforeEach, describe, expect, it, vi } from "vitest";
import { useStore } from "../store";
import { useAuth } from "../auth";
import { toast } from "../toast";

vi.mock("../llm", () => ({
  runAgent: vi.fn().mockResolvedValue("started"),
  isLocalBaseUrl: vi.fn(() => false),
}));
import { runAgent } from "../llm";
import {
  checkAuthGate,
  fireHostTurnGuarded,
  __resetHostTurnForTests,
} from "../hostTurn";

const runAgentMock = vi.mocked(runAgent);
// setup.ts 只有 toastErrorMock/toastWarningMock;info 用 vi.spyOn
// (handoffDispatch.test.ts :123 同款先例),不改共享 setup。
const toastInfoSpy = vi.spyOn(toast, "info");

const PAID_SNAPSHOT = {
  user_id: "usr_t", provider: "wechat", plan: "trial", status: "active",
  has_access: true,
  trial_expires_at: new Date(Date.now() + 5 * 86400000).toISOString(),
  subscription_expires_at: null,
};

describe("hostTurn 公共闸序", () => {
  beforeEach(() => {
    __resetHostTurnForTests();
    runAgentMock.mockReset();
    runAgentMock.mockResolvedValue("started");
    toastInfoSpy.mockClear();
    useAuth.setState({ settled: true, snapshot: PAID_SNAPSHOT as never });
    useStore.setState({
      llmStreaming: false, codingMode: false,
      // BYOK 非内置 provider(store 默认 yunhou 内置,无 key 也过 key 闸,
      // 无法覆盖 no_key 分支)——显式给 openai-compatible + 非本地端点。
      llm: {
        ...useStore.getState().llm,
        provider: "openai-compatible",
        baseUrl: "https://api.deepseek.com/v1",
        apiKey: "k",
      },
    });
  });

  it("checkAuthGate:settled=false → auth_unsettled;未登录 → no_auth;内置无付费 → no_paid;全过 → null", () => {
    useAuth.setState({ settled: false, snapshot: null });
    expect(checkAuthGate()).toBe("auth_unsettled");
    useAuth.setState({ settled: true, snapshot: null });
    expect(checkAuthGate()).toBe("no_auth");
    useAuth.setState({ settled: true, snapshot: { ...PAID_SNAPSHOT, has_access: false, trial_expires_at: null } as never });
    useStore.setState((s) => ({ llm: { ...s.llm, provider: "yunhou" } }));
    expect(checkAuthGate()).toBe("no_paid");
    useAuth.setState({ settled: true, snapshot: PAID_SNAPSHOT as never });
    expect(checkAuthGate()).toBeNull();
  });

  // 桌面 Chat 统一付费/7天试用两态：过期后无论自备模型还是内置模型均返回 no_paid。
  it("checkAuthGate:expired + BYOK / 内置模型均返回 no_paid", () => {
    useAuth.setState({
      settled: true,
      snapshot: { ...PAID_SNAPSHOT, has_access: false, trial_expires_at: null } as never,
    });
    useStore.setState((s) => ({ llm: { ...s.llm, provider: "openai-compatible" }, codingMode: true }));
    expect(checkAuthGate()).toBe("no_paid");
    useStore.setState((s) => ({ llm: { ...s.llm, provider: "yunhou" } }));
    expect(checkAuthGate()).toBe("no_paid");
  });

  it("闸序:缺 key 静默 no_key;busy toast 策略 toast 一句;全过才记冷却", async () => {
    useStore.setState((s) => ({ llm: { ...s.llm, apiKey: "" } }));
    expect(await fireHostTurnGuarded({ userText: "w", displayText: "d" }, { cooldownKey: "p1", cooldownMs: 10_000 })).toBe("no_key");
    expect(runAgentMock).not.toHaveBeenCalled();
    useStore.setState((s) => ({ llm: { ...s.llm, apiKey: "k" }, llmStreaming: true }));
    expect(await fireHostTurnGuarded({ userText: "w", displayText: "d" }, { cooldownKey: "p1", cooldownMs: 10_000, busyPolicy: "toast" })).toBe("busy");
    expect(toastInfoSpy).toHaveBeenCalledTimes(1);
    // busy/闸失败不烧冷却:恢复后立即发仍放行。
    useStore.setState({ llmStreaming: false });
    expect(await fireHostTurnGuarded({ userText: "w", displayText: "d" }, { cooldownKey: "p1", cooldownMs: 10_000 })).toBe("started");
    expect(runAgentMock).toHaveBeenCalledTimes(1);
    // 冷却窗口内第二次 → cooldown,不发。
    expect(await fireHostTurnGuarded({ userText: "w", displayText: "d" }, { cooldownKey: "p1", cooldownMs: 10_000 })).toBe("cooldown");
    expect(runAgentMock).toHaveBeenCalledTimes(1);
  });

  it("busyPolicy=drop:静默丢弃不 toast", async () => {
    useStore.setState({ llmStreaming: true });
    expect(await fireHostTurnGuarded({ userText: "w", displayText: "d" }, { busyPolicy: "drop" })).toBe("busy");
    expect(toastInfoSpy).not.toHaveBeenCalled();
    expect(runAgentMock).not.toHaveBeenCalled();
  });

  // Phase 3 Task 4(2026-10-17):凭据闸 —— BYOK 空 key 但当前 active 模型
  // 对应的库 provider 是 OAuth 认证时,key 闸不再拦(token 只在 Rust 侧
  // 解析,前端只看 auth_kind)。
  it("oauth 凭据放行:空 key + active provider auth_kind=oauth → 不判 no_key", async () => {
    useStore.setState((s) => ({
      llm: { ...s.llm, apiKey: "" },
      modelLibraryProviders: [
        {
          id: "p_oauth001",
          name: "Kimi 套餐",
          auth_kind: "oauth",
          chat: {
            base_url: "https://api.kimi.com/coding/v1",
            reasoning_model: null,
            thinking: "off",
            max_context_messages: 50,
          },
          anthropic: null,
          openai: null,
          models: [{ id: "kimi-k2.5" }],
        },
      ],
      activeModelId: "p_oauth001:kimi-k2.5",
    }));
    expect(
      await fireHostTurnGuarded({ userText: "w", displayText: "d" }, { cooldownKey: "p_oauth", cooldownMs: 10_000 }),
    ).toBe("started");
    expect(runAgentMock).toHaveBeenCalledTimes(1);
  });

  it("存在有效全局远端绑定时 fireHostTurnGuarded 显式传 agentTargetOverride: null 并保留绑定与切换便签（[B3]）", async () => {
    const remoteBinding = {
      tabId: "remote:dev-b:tab-1",
      agentId: "claude-code",
      displayName: "Claude Code",
      label: "RemoteMac",
      deviceId: "dev-b",
      deviceName: "RemoteMac",
      generation: "10:1",
    };
    useStore.setState({
      agentTarget: remoteBinding,
      pendingAgentTargetNote: "保留切换便签",
    });
    expect(
      await fireHostTurnGuarded({
        userText: "analyze config",
        displayText: "analyze",
        inlineOptimizeAgent: "claude-code",
        inlineOptimizeAttemptId: "opt-1",
      }),
    ).toBe("started");
    expect(runAgentMock).toHaveBeenCalledWith(
      expect.objectContaining({
        messageKind: "host",
        agentTargetOverride: null,
        inlineOptimizeAttemptId: "opt-1",
      }),
    );
    expect(useStore.getState().agentTarget).toEqual(remoteBinding);
    expect(useStore.getState().pendingAgentTargetNote).toBe("保留切换便签");
  });
});
