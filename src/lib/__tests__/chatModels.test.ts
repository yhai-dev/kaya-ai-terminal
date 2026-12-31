// 内置模型目录数据层(model picker,2026-09-28)测试:
// 展示序(E5)、隐藏判定(§3.3 + E6 并案)、TTL 缓存与失败退避(E4)、
// thinking 静态清单(E1)、登录态联动(§3.1 时机①)。
import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { invokeMock } from "../../test/setup";
import {
  BUILTIN_MODELS_NO_THINKING,
  CHAT_MODELS_TTL_MS,
  builtinModelSupportsThinking,
  chatModelsBackoffMs,
  orderChatModels,
  pickerHidden,
  selectionDisplayName,
  useChatModels,
  watchChatModelsAuth,
  type ChatModelEntry,
} from "../chatModels";
import { useStore } from "../store";
import { useAuth } from "../auth";

const entry = (
  id: string,
  display_name: string,
  isDefault = false,
): ChatModelEntry => ({
  id,
  display_name,
  provider: "p",
  default: isDefault,
});

function resetChatModels() {
  useChatModels.setState({
    status: "idle",
    models: [],
    fetchedAt: 0,
    failures: 0,
    nextRetryAt: 0,
  });
}

beforeEach(() => {
  resetChatModels();
  invokeMock.mockReset();
});

afterEach(() => {
  vi.useRealTimers();
});

describe("orderChatModels(E5:服务端字典序、default 不保证首位)", () => {
  it("default 条目最前,其余按 display_name", () => {
    // 服务端按 id 字典序返回:default 条目夹在中间。
    const server = [
      entry("a-model", "Zulu"),
      entry("deepseek-v4-flash", "DeepSeek V4 Flash", true),
      entry("kimi-k2", "Kimi K2"),
    ];
    const ordered = orderChatModels(server);
    expect(ordered.map((m) => m.id)).toEqual([
      "deepseek-v4-flash",
      "kimi-k2",
      "a-model",
    ]);
    // 不改原数组(服务端原始顺序保留在 store)。
    expect(server[0]!.id).toBe("a-model");
  });
});

describe("pickerHidden(§3.3 + E6 契约预警并案)", () => {
  it("idle / unauthorized / forbidden / not_enabled → 隐藏", () => {
    const models = [entry("m1", "M1")];
    expect(pickerHidden("idle", models)).toBe(true);
    expect(pickerHidden("unauthorized", models)).toBe(true);
    // legacy 口径:无订阅 403 → 隐藏(走现有无权限 UI)。
    expect(pickerHidden("forbidden", models)).toBe(true);
    expect(pickerHidden("not_enabled", models)).toBe(true);
  });

  it("ok + 空数组 → 隐藏(R7 gateway 接管后「无计费账号」的形态)", () => {
    expect(pickerHidden("ok", [])).toBe(true);
    expect(pickerHidden("ok", [entry("m1", "M1")])).toBe(false);
  });

  it("瞬时失败(rate_limited/unavailable):有陈旧缓存就继续显示", () => {
    const stale = [entry("m1", "M1")];
    expect(pickerHidden("rate_limited", stale)).toBe(false);
    expect(pickerHidden("unavailable", stale)).toBe(false);
    expect(pickerHidden("unavailable", [])).toBe(true);
  });
});

describe("selectionDisplayName", () => {
  const models = [entry("kimi-k2", "Kimi K2")];
  it("跟随默认(空 id)→ null(UI 用 i18n 文案)", () => {
    expect(selectionDisplayName(models, "")).toBeNull();
  });
  it("显式选择 → display_name;选择不在目录(缓存过期窗口)→ 回退 id", () => {
    expect(selectionDisplayName(models, "kimi-k2")).toBe("Kimi K2");
    expect(selectionDisplayName(models, "retired")).toBe("retired");
  });
});

describe("chatModelsBackoffMs(E4 指数退避)", () => {
  it("30s 起步指数翻倍,封顶 10min", () => {
    expect(chatModelsBackoffMs(1)).toBe(30_000);
    expect(chatModelsBackoffMs(2)).toBe(60_000);
    expect(chatModelsBackoffMs(3)).toBe(120_000);
    expect(chatModelsBackoffMs(100)).toBe(600_000);
  });
});

describe("builtinModelSupportsThinking(E1 静态清单)", () => {
  it("清单今天是空集(deepseek-v4-flash 支持 thinking),机制先行", () => {
    // E1:thinking_enabled 被服务端原样透传,不做能力剥离 —— 清单必须
    // 存在且可查;deploy 侧上线不接 thinking 的模型时往里加 id。
    expect(BUILTIN_MODELS_NO_THINKING).toBeInstanceOf(Set);
    expect(builtinModelSupportsThinking("deepseek-v4-flash")).toBe(true);
    // 跟随默认(空 id)按支持处理。
    expect(builtinModelSupportsThinking("")).toBe(true);
  });

  it("清单内 id → false(注入临时条目验证机制本身;deploy 侧上线后这里是真实 id)", () => {
    const mutable = BUILTIN_MODELS_NO_THINKING as Set<string>;
    mutable.add("test-no-think");
    try {
      expect(builtinModelSupportsThinking("test-no-think")).toBe(false);
      expect(builtinModelSupportsThinking("deepseek-v4-flash")).toBe(true);
    } finally {
      mutable.delete("test-no-think");
    }
  });

  it("服务端目录 supports_reasoning 优先于默认支持（显式模型与跟随默认均生效）", () => {
    const models: ChatModelEntry[] = [
      {
        id: "default-no-reason",
        display_name: "Default No Reason",
        provider: "openai",
        default: true,
        supports_reasoning: false,
      },
      {
        id: "reason-model",
        display_name: "Reason Model",
        provider: "deepseek",
        default: false,
        supports_reasoning: true,
      },
      {
        id: "legacy-model",
        display_name: "Legacy Model",
        provider: "deepseek",
        default: false,
      },
    ];
    expect(builtinModelSupportsThinking("", models)).toBe(false);
    expect(builtinModelSupportsThinking("default-no-reason", models)).toBe(false);
    expect(builtinModelSupportsThinking("reason-model", models)).toBe(true);
    expect(builtinModelSupportsThinking("legacy-model", models)).toBe(true);
  });
});

describe("useChatModels.refresh(TTL + 退避 + 去重)", () => {
  it("ok:目录写入 store, TTL 内第二次不再拉", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(1_000_000);
    invokeMock.mockResolvedValue({
      status: "ok",
      models: [entry("deepseek-v4-flash", "DeepSeek V4 Flash", true)],
    });
    await useChatModels.getState().refresh();
    expect(useChatModels.getState().status).toBe("ok");
    expect(useChatModels.getState().models).toHaveLength(1);
    expect(invokeMock).toHaveBeenCalledTimes(1);
    expect(invokeMock).toHaveBeenCalledWith("chat_models_list", undefined);

    // TTL(5min)内:不再打端点(E4:禁止每次开面板都拉)。
    vi.setSystemTime(1_000_000 + CHAT_MODELS_TTL_MS - 1);
    await useChatModels.getState().refresh();
    expect(invokeMock).toHaveBeenCalledTimes(1);

    // 过 TTL:重新拉。
    vi.setSystemTime(1_000_000 + CHAT_MODELS_TTL_MS + 1);
    await useChatModels.getState().refresh();
    expect(invokeMock).toHaveBeenCalledTimes(2);
  });

  it("force 绕过 TTL(model 400/403 后的自动刷新,时机③)", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(1_000_000);
    invokeMock.mockResolvedValue({ status: "ok", models: [entry("m1", "M1")] });
    await useChatModels.getState().refresh();
    await useChatModels.getState().refresh(true);
    expect(invokeMock).toHaveBeenCalledTimes(2);
  });

  it("5 分钟新鲜 TTL 内强刷更新 supports_vision,且接管旧在途请求并遵守账号代际隔离 (W1)", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(1_000_000);
    invokeMock.mockResolvedValueOnce({
      status: "ok",
      models: [{ ...entry("vision-m", "Vision M", true), supports_vision: false }],
    });
    await useChatModels.getState().refresh();
    expect(useChatModels.getState().models[0]?.supports_vision).toBe(false);

    // 10s 后仍在 5 分钟 TTL 内:普通 refresh 被 TTL 闸跳过,refresh(true) 立即刷新视觉能力。
    vi.setSystemTime(1_010_000);
    await useChatModels.getState().refresh();
    expect(invokeMock).toHaveBeenCalledTimes(1);

    let releaseStaleInFlight!: (v: unknown) => void;
    // 模拟过 TTL 后已有一笔旧普通 refresh 在途,随后挂起图片触发 refresh(true) 接管。
    vi.setSystemTime(1_000_000 + CHAT_MODELS_TTL_MS + 5);
    invokeMock.mockImplementationOnce(
      () => new Promise((r) => (releaseStaleInFlight = r)),
    );
    const staleP = useChatModels.getState().refresh();
    invokeMock.mockResolvedValueOnce({
      status: "ok",
      models: [{ ...entry("vision-m", "Vision M", true), supports_vision: true }],
    });
    await useChatModels.getState().refresh(true);
    expect(useChatModels.getState().models[0]?.supports_vision).toBe(true);

    // 旧在途迟到回包(带旧 supports_vision=false)不得覆盖 refresh(true) 的新结果。
    releaseStaleInFlight({
      status: "ok",
      models: [{ ...entry("vision-m", "Vision M", true), supports_vision: false }],
    });
    await staleP;
    expect(useChatModels.getState().models[0]?.supports_vision).toBe(true);
  });

  it("forbidden:清目录 + 记 fetchedAt(TTL 闸管重拉,不打爆限流桶)", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(1_000_000);
    useChatModels.setState({ models: [entry("old", "Old")] });
    invokeMock.mockResolvedValue({ status: "forbidden", models: [] });
    await useChatModels.getState().refresh();
    expect(useChatModels.getState().status).toBe("forbidden");
    expect(useChatModels.getState().models).toEqual([]);
    await useChatModels.getState().refresh();
    expect(invokeMock).toHaveBeenCalledTimes(1);
  });

  it("确定性响应清掉残留退避窗口(瞬时失败退避中拿到 forbidden,TTL 过期后能正常重拉)", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(1_000_000);
    // 先制造一次瞬时失败,推出退避窗口(+30s)。
    invokeMock.mockResolvedValueOnce({
      status: "rate_limited",
      models: [],
      retry_after_secs: 0,
    });
    await useChatModels.getState().refresh();
    expect(useChatModels.getState().nextRetryAt).toBe(1_000_000 + 30_000);
    // force 拉到确定性 forbidden:failures 与 nextRetryAt 都清零。
    invokeMock.mockResolvedValueOnce({ status: "forbidden", models: [] });
    await useChatModels.getState().refresh(true);
    expect(useChatModels.getState().status).toBe("forbidden");
    expect(useChatModels.getState().failures).toBe(0);
    expect(useChatModels.getState().nextRetryAt).toBe(0);
    // TTL 过期后,非 force refresh 不被残留退避窗口挡住。
    vi.setSystemTime(1_000_000 + 30_000 + CHAT_MODELS_TTL_MS + 1);
    invokeMock.mockResolvedValueOnce({ status: "ok", models: [entry("m1", "M1")] });
    await useChatModels.getState().refresh();
    expect(invokeMock).toHaveBeenCalledTimes(3);
  });

  it("rate_limited:退避窗口内不重拉,窗口后允许;保留陈旧目录", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(1_000_000);
    useChatModels.setState({ models: [entry("old", "Old")] });
    invokeMock.mockResolvedValue({
      status: "rate_limited",
      models: [],
      retry_after_secs: 7,
    });
    await useChatModels.getState().refresh();
    const s = useChatModels.getState();
    expect(s.status).toBe("rate_limited");
    expect(s.models).toHaveLength(1); // 陈旧缓存保留
    // Retry-After 7s 与基础退避 30s 取大(限流桶保护优先)。
    expect(s.nextRetryAt).toBe(1_000_000 + 30_000);

    await useChatModels.getState().refresh(); // 退避窗口内 → 不拉
    expect(invokeMock).toHaveBeenCalledTimes(1);
    vi.setSystemTime(1_000_000 + 30_001);
    invokeMock.mockResolvedValue({ status: "ok", models: [entry("m1", "M1")] });
    await useChatModels.getState().refresh();
    expect(invokeMock).toHaveBeenCalledTimes(2);
    expect(useChatModels.getState().failures).toBe(0);
  });

  it("unavailable(invoke reject):指数退避,不推进 fetchedAt", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(1_000_000);
    invokeMock.mockRejectedValue(new Error("network down"));
    await useChatModels.getState().refresh();
    const s = useChatModels.getState();
    expect(s.status).toBe("unavailable");
    expect(s.failures).toBe(1);
    expect(s.nextRetryAt).toBe(1_000_000 + 30_000);
    await useChatModels.getState().refresh();
    expect(invokeMock).toHaveBeenCalledTimes(1);
    // 第二次失败:退避翻倍。
    vi.setSystemTime(1_000_000 + 30_001);
    await useChatModels.getState().refresh();
    expect(useChatModels.getState().nextRetryAt).toBe(1_000_000 + 30_001 + 60_000);
  });

  it("并发 refresh 共享同一在途请求(去重)", async () => {
    let release!: (v: unknown) => void;
    invokeMock.mockImplementation(
      () => new Promise((r) => (release = r)),
    );
    const p1 = useChatModels.getState().refresh();
    const p2 = useChatModels.getState().refresh();
    release({ status: "ok", models: [] });
    await Promise.all([p1, p2]);
    expect(invokeMock).toHaveBeenCalledTimes(1);
  });

  it("跨账号迟到回包不得写回当前缓存", async () => {
    const snap = (user_id: string) => ({
      user_id,
      provider: "wechat" as const,
      nickname: null,
      email: null,
      plan: "monthly" as const,
      status: "active" as const,
      has_access: true,
      trial_started_at: null,
      trial_expires_at: null,
      subscription_expires_at: null,
      verified_at: "2026-12-16T00:00:00Z",
    });
    useAuth.setState({ snapshot: snap("u1") });
    let release!: (v: unknown) => void;
    invokeMock.mockImplementationOnce(() => new Promise((r) => (release = r)));
    const p = useChatModels.getState().refresh(true);
    // 账号 u1 的目录请求在途时切到账号 u2。
    useAuth.setState({ snapshot: snap("u2") });
    release({ status: "ok", models: [entry("model-of-u1", "U1")] });
    await p;
    expect(useChatModels.getState().models).toEqual([]);
    expect(useChatModels.getState().status).toBe("idle");
  });

  it("身份或权益变化后的强刷不得复用旧在途请求", async () => {
    const snap = (has_access: boolean) => ({
      user_id: "u1",
      provider: "wechat" as const,
      nickname: null,
      email: null,
      plan: "monthly" as const,
      status: "active" as const,
      has_access,
      trial_started_at: null,
      trial_expires_at: null,
      subscription_expires_at: null,
      verified_at: "2026-12-16T00:00:00Z",
    });
    useAuth.setState({ snapshot: snap(true) });
    let releaseFirst!: (v: unknown) => void;
    invokeMock.mockImplementationOnce(() => new Promise((r) => (releaseFirst = r)));
    const p1 = useChatModels.getState().refresh(true);
    // 权益变化后强刷:必须另起一次请求,不得复用旧在途。
    useAuth.setState({ snapshot: snap(false) });
    invokeMock.mockResolvedValueOnce({ status: "forbidden", models: [] });
    const p2 = useChatModels.getState().refresh(true);
    releaseFirst({ status: "ok", models: [entry("m1", "M1")] });
    await Promise.all([p1, p2]);
    expect(invokeMock).toHaveBeenCalledTimes(2);
    // 旧在途回包不得覆盖新答案。
    expect(useChatModels.getState().status).toBe("forbidden");
    expect(useChatModels.getState().models).toEqual([]);
  });

  it("A→B→A 身份回绕(ABA):旧在途回包仍作废(A4)", async () => {
    const snap = (user_id: string) => ({
      user_id,
      provider: "wechat" as const,
      nickname: null,
      email: null,
      plan: "monthly" as const,
      status: "active" as const,
      has_access: true,
      trial_started_at: null,
      trial_expires_at: null,
      subscription_expires_at: null,
      verified_at: "2026-12-16T00:00:00Z",
    });
    useAuth.setState({ snapshot: snap("u1") });
    let release!: (v: unknown) => void;
    invokeMock.mockImplementationOnce(() => new Promise((r) => (release = r)));
    const p1 = useChatModels.getState().refresh(true);
    useAuth.setState({ snapshot: snap("u2") });
    useAuth.setState({ snapshot: snap("u1") });
    release({ status: "ok", models: [entry("stale", "Stale")] });
    await p1;
    expect(useChatModels.getState().models).toEqual([]);
    expect(useChatModels.getState().status).toBe("idle");
  });

  it("同账号登出再登录 / 到期时间变化也算新代际(A4)", async () => {
    const snap = (expires: string | null) => ({
      user_id: "u1",
      provider: "wechat" as const,
      nickname: null,
      email: null,
      plan: "monthly" as const,
      status: "active" as const,
      has_access: true,
      trial_started_at: null,
      trial_expires_at: null,
      subscription_expires_at: expires,
      verified_at: "2026-12-16T00:00:00Z",
    });
    useAuth.setState({ snapshot: snap("2027-01-01T00:00:00Z") });
    let release!: (v: unknown) => void;
    invokeMock.mockImplementationOnce(() => new Promise((r) => (release = r)));
    const p1 = useChatModels.getState().refresh(true);
    // 同账号续费:plan/status/has_access 都没变,只有到期时间变了。
    useAuth.setState({ snapshot: snap("2027-02-01T00:00:00Z") });
    release({ status: "ok", models: [entry("stale", "Stale")] });
    await p1;
    expect(useChatModels.getState().models).toEqual([]);
  });

  it("更晚的请求先完成时,旧在途回包不得覆盖新目录(A4)", async () => {
    let releaseOld!: (v: unknown) => void;
    let releaseNew!: (v: unknown) => void;
    invokeMock.mockImplementationOnce(() => new Promise((r) => (releaseOld = r)));
    invokeMock.mockImplementationOnce(() => new Promise((r) => (releaseNew = r)));
    const oldP = useChatModels.getState().refresh(true);
    const newP = useChatModels.getState().refresh(true);
    releaseNew({ status: "ok", models: [entry("new", "New")] });
    await newP;
    expect(useChatModels.getState().models.map((m) => m.id)).toEqual(["new"]);
    releaseOld({ status: "ok", models: [entry("old", "Old")] });
    await oldP;
    expect(useChatModels.getState().models.map((m) => m.id)).toEqual(["new"]);
  });
});

describe("watchChatModelsAuth(§3.1 时机①:登录态建立/恢复)", () => {
  const snapshot = (has_access: boolean) => ({
    user_id: "u1",
    provider: "wechat" as const,
    nickname: null,
    email: null,
    plan: "monthly" as const,
    status: "active" as const,
    has_access,
    trial_started_at: null,
    trial_expires_at: null,
    subscription_expires_at: null,
    verified_at: "2026-09-28T00:00:00Z",
  });

  beforeEach(() => {
    const base = useStore.getState().llm;
    useStore.setState({ llm: { ...base, provider: "yunhou" } });
    useAuth.setState({ snapshot: null });
  });

  it("无权限 → 有权限迁移时拉一次目录", async () => {
    invokeMock.mockResolvedValue({ status: "ok", models: [entry("m1", "M1")] });
    const un = watchChatModelsAuth();
    // boot 时已无权限:不拉。
    expect(invokeMock).not.toHaveBeenCalled();
    useAuth.setState({ snapshot: snapshot(true) });
    await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(1));
    un();
  });

  it("boot 时已登录且有权限:安装即拉一次", async () => {
    useAuth.setState({ snapshot: snapshot(true) });
    invokeMock.mockResolvedValue({ status: "ok", models: [] });
    const un = watchChatModelsAuth();
    await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(1));
    un();
  });

  it("权限丢失(登出/到期):清缓存回 idle", async () => {
    useChatModels.setState({
      status: "ok",
      models: [entry("m1", "M1")],
      fetchedAt: Date.now(),
    });
    useAuth.setState({ snapshot: snapshot(true) });
    const un = watchChatModelsAuth();
    useAuth.setState({ snapshot: null });
    expect(useChatModels.getState().status).toBe("idle");
    expect(useChatModels.getState().models).toEqual([]);
    un();
  });

  it("BYOK 模式权益刷新成功仍同步刷新目录,不再清空已加载目录 (G2)", async () => {
    const base = useStore.getState().llm;
    useStore.setState({ llm: { ...base, provider: "openai-compatible" } });
    useAuth.setState({ snapshot: snapshot(true) });
    invokeMock.mockResolvedValue({ status: "ok", models: [entry("m1", "M1")] });
    const un = watchChatModelsAuth();
    expect(invokeMock).not.toHaveBeenCalled();
    useChatModels.setState({
      status: "ok",
      models: [entry("byok-visible", "Byok Visible")],
      fetchedAt: Date.now(),
    });
    invokeMock.mockClear();
    useAuth.setState({
      snapshot: { ...snapshot(true), verified_at: "2026-09-29T00:00:00Z" },
    });
    // 同一次权益刷新先把既有目录保留下来,再强刷一次目录。
    expect(useChatModels.getState().models.map((m) => m.id)).toEqual(["byok-visible"]);
    await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(1));
    await vi.waitFor(() =>
      expect(useChatModels.getState().models.map((m) => m.id)).toEqual(["m1"]),
    );
    un();
  });

  it("直接切换付费账号时先清旧目录,新账号刷新失败也不沿用旧模型 (A4/B16)", async () => {
    const account = (user_id: string) => ({
      user_id,
      provider: "wechat" as const,
      nickname: null,
      email: null,
      plan: "monthly" as const,
      status: "active" as const,
      has_access: true,
      trial_started_at: null,
      trial_expires_at: null,
      subscription_expires_at: "2027-01-01T00:00:00Z",
      verified_at: "2026-12-16T00:00:00Z",
    });
    invokeMock.mockResolvedValueOnce({
      status: "ok",
      models: [entry("account-a-model", "Account A")],
    });
    useAuth.setState({ snapshot: account("u1") });
    const un = watchChatModelsAuth();
    await vi.waitFor(() =>
      expect(useChatModels.getState().models.map((m) => m.id)).toEqual(["account-a-model"]),
    );

    invokeMock.mockResolvedValueOnce({ status: "unavailable", models: [] });
    useAuth.setState({ snapshot: account("u2") });
    // 身份变化当刻旧目录必须已清,不等新账号请求返回。
    expect(useChatModels.getState().models).toEqual([]);
    expect(useChatModels.getState().status).toBe("idle");
    await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(2));
    await vi.waitFor(() => expect(useChatModels.getState().status).toBe("unavailable"));
    expect(useChatModels.getState().models).toEqual([]);
    un();
  });

  it("同一权益快照的事件与 IPC 回执只触发一次目录刷新 (D1)", async () => {
    const initial = snapshot(true);
    useAuth.setState({ snapshot: initial });
    const un = watchChatModelsAuth();
    await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(1));

    const refreshed = { ...initial, verified_at: "2026-09-29T00:00:00Z" };
    invokeMock.mockReset();
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "auth_check_entitlement") return refreshed;
      if (cmd === "chat_models_list") {
        return { status: "ok", models: [entry("m2", "M2")] };
      }
      throw new Error(`unexpected invoke: ${cmd}`);
    });
    useAuth.setState({ snapshot: refreshed }); // Tauri auth:entitlement-updated
    await useAuth.getState().checkEntitlement(); // 同一份回执再写一次
    await vi.waitFor(() => expect(useChatModels.getState().models.map((m) => m.id)).toEqual(["m2"]));

    const listCalls = invokeMock.mock.calls.filter((c) => c[0] === "chat_models_list");
    expect(listCalls).toHaveLength(1);
    un();
  });

  // 同权益仅 verified_at 更新的内置换票不发布 auth:entitlement-updated
  // （见 auth_tauri settle_chat_refresh_same_entitlement_does_not_emit_after_401_replay）。
  it("换票发现权益变化 → 目录刷新一次 (P1)", async () => {
    useAuth.setState({ snapshot: snapshot(false) });
    const un = watchChatModelsAuth();
    invokeMock.mockResolvedValue({ status: "ok", models: [entry("m1", "M1")] });
    useAuth.setState({ snapshot: snapshot(true) });
    await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(1));
    await new Promise((r) => setTimeout(r, 20));
    expect(invokeMock).toHaveBeenCalledTimes(1);
    un();
  });

  it("AA8: 目录刷新、跨端同构边界语料与真实 localStorage 持久化恢复统一拦截凭据形态及含 _/- 的不透明长 token", async () => {
    const { useStore, isValidBuiltinModelId, sanitizeBuiltinModelId } = await import("../store");
    // 与 Rust yunhou_models.rs 逐项对应的跨端共享有效/无效样例集
    for (const validId of [
      "kimi-k2",
      "deepseek-v4-flash",
      "claude-sonnet-4-20250514",
      "accounts/fireworks/models/deepseek-v3",
      "nova-v1:0@us",
      "deepseek-r1-distill-qwen-32b-instruct",
    ]) {
      expect(isValidBuiltinModelId(validId)).toBe(true);
    }
    for (const invalidId of [
      "",
      "  kimi-k2 ",
      "_leading-underscore",
      "vendor/../traversal",
      "vendor//double-slash",
      "sk-live-1234567890abcdef123456",
      "vendor:sk-live-1234567890abcdef123456",
      "vendor.ghp_abcdefghijklmnopqrstuvwxyz0123456789",
      "vendor_ghp_abcdefghijklmnopqrstuvwxyz0123456789",
      "vendor-sk-live-1234567890abcdef123456",
      "ghp_1234567890abcdef1234567890abcdef1234",
      "token_EXAMPLE_PLACEHOLDER",
      "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1MSJ9.sig",
      "org@eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1MSJ9.sig",
      "Bearer abcdefgh123456",
      "https://user:pass@example.com/v1",
      "model?api_key=secret12345",
      "aB3dE5fG7hI9_jK1lM3nO5pQ7-rS9tU1vW3xY5",
      "a1b2c3d4e5_f6a7b8c9d0-12345678abcd",
      "a".repeat(129),
      "A1b2C3d4".repeat(4),
      "bad\nmodel",
    ]) {
      expect(isValidBuiltinModelId(invalidId)).toBe(false);
    }
    expect(sanitizeBuiltinModelId("  kimi-k2 ")).toBe("kimi-k2");
    expect(sanitizeBuiltinModelId("vendor.ghp_abcdefghijklmnopqrstuvwxyz0123456789")).toBe("");
    expect(sanitizeBuiltinModelId("aB3dE5fG7hI9_jK1lM3nO5pQ7-rS9tU1vW3xY5")).toBe("");

    useStore.getState().setBuiltinChatModel("vendor.ghp_abcdefghijklmnopqrstuvwxyz0123456789");
    expect(useStore.getState().builtinChatModel).toBe("");
    useStore.getState().setBuiltinChatModel("kimi-k2");
    expect(useStore.getState().builtinChatModel).toBe("kimi-k2");

    // 真实 localStorage 历史持久化反序列化与恢复校验（rehydrate）
    const persistOpts = useStore.persist.getOptions();
    const storageKey = persistOpts.name!;
    localStorage.setItem(
      storageKey,
      JSON.stringify({
        state: { builtinChatModel: "vendor.ghp_abcdefghijklmnopqrstuvwxyz0123456789" },
        version: persistOpts.version,
      }),
    );
    await useStore.persist.rehydrate();
    expect(useStore.getState().builtinChatModel).toBe("");

    localStorage.setItem(
      storageKey,
      JSON.stringify({
        state: { builtinChatModel: "aB3dE5fG7hI9_jK1lM3nO5pQ7-rS9tU1vW3xY5" },
        version: persistOpts.version,
      }),
    );
    await useStore.persist.rehydrate();
    expect(useStore.getState().builtinChatModel).toBe("");

    localStorage.setItem(
      storageKey,
      JSON.stringify({
        state: { builtinChatModel: "deepseek-v4-flash" },
        version: persistOpts.version,
      }),
    );
    await useStore.persist.rehydrate();
    expect(useStore.getState().builtinChatModel).toBe("deepseek-v4-flash");

    invokeMock.mockResolvedValue({
      status: "ok",
      models: [
        entry("vendor:sk-live-1234567890abcdef123456", "Secret"),
        entry("vendor.ghp_abcdefghijklmnopqrstuvwxyz0123456789", "EmbeddedPAT"),
        entry("aB3dE5fG7hI9_jK1lM3nO5pQ7-rS9tU1vW3xY5", "OpaqueUrlSafe"),
        entry("eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1MSJ9.sig", "JWT"),
        entry("kimi-k2", "Kimi K2"),
      ],
    });
    await useChatModels.getState().refresh(true);
    expect(useChatModels.getState().models.map((m) => m.id)).toEqual(["kimi-k2"]);
  });
});
