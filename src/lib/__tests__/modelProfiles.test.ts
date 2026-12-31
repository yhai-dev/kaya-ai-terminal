// 2026-08-29 模型一级公民:switchActiveModel 的 keychain 读取 + 投影。
import { describe, it, expect, beforeEach, vi } from "vitest";
import { useAuth } from "../auth";
import { useStore, builtinModelProfile, type ModelProfile } from "../store";
import { switchActiveModel, profileDisplayName, invalidateInFlightSwitches, beginModelLibraryMutation } from "../modelProfiles";
import { llmApiKeyName, SECRET_KEY_LLM_API_KEY, acquireLegacyChatSource, releaseLegacyChatSource } from "../secrets";
import { invokeMock } from "../../test/setup";

// R2 评审修复(2026-08-29):legacy `llm_api_key` 回落只服务迁移派生的
// profile —— byokA 带 legacyKeyFallback 标记(模拟 v39 迁移派生条目),
// byokB 不带(模拟「+ 添加模型」新建条目,无回落资格)。
const byokA: ModelProfile = {
  id: "m_aaaa0001",
  kind: "byok",
  name: "DeepSeek 官方",
  baseUrl: "https://api.deepseek.com/v1",
  model: "deepseek-chat",
  reasoningModel: "deepseek-chat",
  thinking: false,
  maxContextMessages: 50,
  legacyKeyFallback: true,
};

const byokB: ModelProfile = {
  id: "m_bbbb0002",
  kind: "byok",
  name: "OpenAI",
  baseUrl: "https://api.openai.com/v1",
  model: "gpt-4o-mini",
  reasoningModel: "gpt-4o-mini",
  thinking: false,
  maxContextMessages: 50,
};

function mockKeychain(initial: Record<string, string> = {}) {
  const keychain = new Map<string, string>(Object.entries(initial));
  invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === "codex_runtime_prepare_switch") return {conversation_id:"selected",handoff_summary:null,summary_redactions:0};
    const a = (args ?? {}) as { key?: string; value?: string };
    if (cmd === "secret_get") return keychain.get(a.key!) ?? null;
    if (cmd === "secret_set") { keychain.set(a.key!, a.value!); return undefined; }
    if (cmd === "secret_delete") { keychain.delete(a.key!); return undefined; }
    return undefined;
  });
  return keychain;
}

beforeEach(() => {
  localStorage.clear();
  useStore.setState({
    modelProfiles: [builtinModelProfile(), byokA],
    activeModelId: "builtin",
    legacyChatProfiles: [],
  });
  useStore.getState().setActiveModel("builtin", "");
});

describe("switchActiveModel", () => {
  it.each(["session", "route", "login"])("切换等待中的 %s 已变化，不能把原选择应用于新上下文", async (scenario) => {
    useStore.setState({ currentConversationId: "original", chatSessionId: "session-a" });
    let resume!: () => void;
    const entered = new Promise<void>((ready) => {
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === (scenario === "login" ? "codex_runtime_prepare_switch" : "secret_get")) {
          ready();
          await new Promise<void>((resolve) => { resume = resolve; });
        }
        if (cmd === "secret_get") return "fixture";
        if (cmd === "codex_runtime_prepare_switch") return {conversation_id:"selected",handoff_summary:null,summary_redactions:0};
      });
    });
    const result = switchActiveModel(byokA.id);
    await entered;
    if (scenario === "session") {
      useStore.setState({ currentConversationId: "another", chatSessionId: "session-b" });
    } else if (scenario === "route") {
      const profiles = useStore.getState().modelProfiles;
      useStore.setState({ modelProfiles: [builtinModelProfile(), { ...byokA, baseUrl: "https://other.test" }] });
      useStore.setState({ modelProfiles: profiles });
    } else {
      const snapshot = useAuth.getState().snapshot;
      useAuth.setState({ snapshot: { ...snapshot, user_id: "other" } as NonNullable<typeof snapshot> });
      useAuth.setState({ snapshot });
    }
    resume();
    expect(await result).toBeNull();
    expect(useStore.getState().activeModelId).toBe("builtin");
    expect(useStore.getState().currentConversationId).toBe(scenario === "session" ? "another" : "original");
    if (scenario !== "login") expect(invokeMock.mock.calls.some(([cmd]) => cmd === "codex_runtime_prepare_switch")).toBe(false);
    useStore.setState({currentConversationId: ""});
  });

  it("切 byok:从 keychain 读 per-profile key 并投影进 llm", async () => {
    mockKeychain({ [llmApiKeyName("m_aaaa0001")]: "sk-profile-a" });
    const p = await switchActiveModel("m_aaaa0001");
    expect(p?.id).toBe("m_aaaa0001");
    const s = useStore.getState();
    expect(s.activeModelId).toBe("m_aaaa0001");
    expect(s.llm.provider).toBe("openai-compatible");
    expect(s.llm.apiKey).toBe("sk-profile-a");
    expect(s.llm.model).toBe("deepseek-chat");
  });

  it("keychain 无该 profile 的 key:按空 key 切换(用户稍后在 Settings 补)", async () => {
    mockKeychain();
    await switchActiveModel("m_aaaa0001");
    expect(useStore.getState().llm.apiKey).toBe("");
    expect(useStore.getState().activeModelId).toBe("m_aaaa0001");
  });

  it("keychain 读失败:降级空 key 切换,不抛出", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "codex_runtime_prepare_switch") return {conversation_id:"selected",handoff_summary:null,summary_redactions:0};
      if (cmd === "secret_get") throw new Error("keychain locked");
      return undefined;
    });
    const p = await switchActiveModel("m_aaaa0001");
    expect(p?.id).toBe("m_aaaa0001");
    expect(useStore.getState().llm.apiKey).toBe("");
  });

  // R1 评审修复(2026-08-29):standby byok profile 的 legacy key 回落。
  // 场景:active 是 builtin 时 initSecretsFromKeychain 的复制前移不覆盖
  // standby byok,真实 key 只在旧单 key `llm_api_key` 下;首次切换到该
  // profile 时 per-profile key 缺失,必须回落 legacy 并复制前移。
  // PR #203(2026-11-23):复制前移写旧 m_ 槽要求旧源仍在(未上推条目在
  // legacyChatProfiles 里)—— 生产形态下 m_ 槽只可能随未上推旧源存在。
  it("per-profile key 缺失 + legacy 存在:回落 legacy 切换,并复制前移(legacy 保留)", async () => {
    useStore.setState({ legacyChatProfiles: [byokA] });
    const keychain = mockKeychain({ [SECRET_KEY_LLM_API_KEY]: "sk-legacy" });
    await switchActiveModel("m_aaaa0001");
    const s = useStore.getState();
    expect(s.llm.apiKey).toBe("sk-legacy");
    // 复制前移:per-profile key 落 legacy 值;旧单 key 保留(回滚兜底)
    expect(keychain.get(llmApiKeyName("m_aaaa0001"))).toBe("sk-legacy");
    expect(keychain.get(SECRET_KEY_LLM_API_KEY)).toBe("sk-legacy");
  });

  it("per-profile 与 legacy 都有不同值:per-profile 赢,不回读不覆盖", async () => {
    const keychain = mockKeychain({
      [llmApiKeyName("m_aaaa0001")]: "sk-profile-a",
      [SECRET_KEY_LLM_API_KEY]: "sk-legacy-other",
    });
    await switchActiveModel("m_aaaa0001");
    expect(useStore.getState().llm.apiKey).toBe("sk-profile-a");
    expect(keychain.get(llmApiKeyName("m_aaaa0001"))).toBe("sk-profile-a");
    expect(keychain.get(SECRET_KEY_LLM_API_KEY)).toBe("sk-legacy-other");
  });

  it("per-profile 与 legacy 都缺:空 key 切换(既有降级行为)", async () => {
    const keychain = mockKeychain();
    await switchActiveModel("m_aaaa0001");
    expect(useStore.getState().llm.apiKey).toBe("");
    expect(useStore.getState().activeModelId).toBe("m_aaaa0001");
    // 两路都读了,但没有任何复制前移写
    expect(invokeMock.mock.calls.filter(([c]) => c === "secret_set")).toHaveLength(0);
    expect(keychain.size).toBe(0);
  });

  // R2 评审修复(2026-08-29):未带 legacyKeyFallback 的 profile(新建条目)
  // 不做 legacy 回落 —— 旧 key 不得绑到无关 endpoint 并经复制前移持久化。
  it("无 legacyKeyFallback 标记 + legacy 存在:空 key 切换,不回落不复制前移", async () => {
    useStore.setState({
      modelProfiles: [builtinModelProfile(), byokA, byokB],
    });
    const keychain = mockKeychain({ [SECRET_KEY_LLM_API_KEY]: "sk-legacy" });
    await switchActiveModel("m_bbbb0002");
    const s = useStore.getState();
    expect(s.activeModelId).toBe("m_bbbb0002");
    expect(s.llm.apiKey).toBe("");
    // 不复制前移:per-profile key 不落 legacy 值;旧单 key 原样保留
    expect(keychain.get(llmApiKeyName("m_bbbb0002"))).toBeUndefined();
    expect(keychain.get(SECRET_KEY_LLM_API_KEY)).toBe("sk-legacy");
  });

  // R2 评审修复(2026-08-29 Minor-1):并发切换代际闸。两次快速切换
  // A→B 的 keychain await 窗口交错,若 A 的读取后落地,旧实现会把 A
  // 投影覆盖 B —— 后进者必须赢,A 的迟到落点作废。
  it("并发切换 A→B:B 先 resolve、A 后 resolve,最终 active 仍是 B", async () => {
    useStore.setState({
      modelProfiles: [builtinModelProfile(), byokA, byokB],
    });
    const pending = new Map<string, (v: string | null) => void>();
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === "codex_runtime_prepare_switch") return {conversation_id:"selected",handoff_summary:null,summary_redactions:0};
      if (cmd === "secret_get") {
        const key = (args as { key: string }).key;
        return new Promise<string | null>((res) => pending.set(key, res));
      }
      return undefined;
    });
    const switchA = switchActiveModel("m_aaaa0001");
    const switchB = switchActiveModel("m_bbbb0002");
    // 逆序放行:先 B 后 A —— A 的迟到落点不得覆盖 B
    pending.get(llmApiKeyName("m_bbbb0002"))?.("sk-b");
    expect(await switchB).not.toBeNull();
    pending.get(llmApiKeyName("m_aaaa0001"))?.("sk-a");
    expect(await switchA).toBeNull(); // 代际过期:返回 null 且不投影
    const s = useStore.getState();
    expect(s.activeModelId).toBe("m_bbbb0002");
    expect(s.llm.model).toBe("gpt-4o-mini");
    expect(s.llm.apiKey).toBe("sk-b");
  });

  // R2 复审修复(2026-08-29 Minor B):no-op 点击(未知 id / 已是 active)
  // 不得消耗代际 —— 否则在途切换的落点被静默作废,用户先前的有效点击
  // 丢失且无 toast。
  it("在途切换期间点当前 active 行 / 未知 id(no-op):不消耗代际,A 照常落地", async () => {
    useStore.setState({
      modelProfiles: [builtinModelProfile(), byokA, byokB],
    });
    const pending = new Map<string, (v: string | null) => void>();
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === "codex_runtime_prepare_switch") return {conversation_id:"selected",handoff_summary:null,summary_redactions:0};
      if (cmd === "secret_get") {
        const key = (args as { key: string }).key;
        return new Promise<string | null>((res) => pending.set(key, res));
      }
      return undefined;
    });
    const switchA = switchActiveModel("m_aaaa0001");
    // no-op 点击:active 是 builtin,点 builtin 行;未知 id 同样 no-op
    expect(await switchActiveModel("builtin")).toBeNull();
    expect(await switchActiveModel("m_nope0000")).toBeNull();
    // 放行 A 的 keychain 读取:no-op 未消耗代际,A 的落点必须生效
    pending.get(llmApiKeyName("m_aaaa0001"))?.("sk-a");
    const p = await switchA;
    expect(p?.id).toBe("m_aaaa0001");
    const s = useStore.getState();
    expect(s.activeModelId).toBe("m_aaaa0001");
    expect(s.llm.apiKey).toBe("sk-a");
  });

  // R3 评审修复(2026-08-29 Minor-2):Settings 保存写了某 byok profile 的
  // keychain key 时,在途切换 await 到的旧值已过期 ——
  // invalidateInFlightSwitches 作废其落点;之后重新点击(新鲜读取)正常
  // 落地(no-op 守卫不拦:目标从未被激活,activeModelId !== id)。
  it("保存写 key 作废在途切换:落点作废不投影旧值,重新切换读到新值并落地", async () => {
    useStore.setState({
      modelProfiles: [builtinModelProfile(), byokA, byokB],
    });
    const pending = new Map<string, (v: string | null) => void>();
    const keychain = new Map<string, string>();
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === "codex_runtime_prepare_switch") return {conversation_id:"selected",handoff_summary:null,summary_redactions:0};
      const a = (args ?? {}) as { key?: string; value?: string };
      if (cmd === "secret_get") {
        return new Promise<string | null>((res) => pending.set(a.key!, res));
      }
      if (cmd === "secret_set") {
        keychain.set(a.key!, a.value!);
        return undefined;
      }
      return undefined;
    });
    // 切换 B 发起(在途,keychain 读挂起)
    const switchB = switchActiveModel("m_bbbb0002");
    // Settings 保存写了 B 的 key(NEW)→ 作废在途切换
    keychain.set(llmApiKeyName("m_bbbb0002"), "sk-new-b");
    invalidateInFlightSwitches();
    // 在途读取以旧值 resolve —— 落点必须作废:返回 null 且不投影
    pending.get(llmApiKeyName("m_bbbb0002"))?.("sk-old-b");
    expect(await switchB).toBeNull();
    expect(useStore.getState().activeModelId).toBe("builtin");
    expect(useStore.getState().llm.apiKey).toBe("");
    // 重新点击 B:no-op 守卫不拦(B 从未激活),新鲜读取拿到 NEW 并落地
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === "codex_runtime_prepare_switch") return {conversation_id:"selected",handoff_summary:null,summary_redactions:0};
      const a = (args ?? {}) as { key?: string };
      if (cmd === "secret_get") return keychain.get(a.key!) ?? null;
      return undefined;
    });
    const p = await switchActiveModel("m_bbbb0002");
    expect(p?.id).toBe("m_bbbb0002");
    const s = useStore.getState();
    expect(s.activeModelId).toBe("m_bbbb0002");
    expect(s.llm.apiKey).toBe("sk-new-b");
  });

  // R4 终审修复(2026-08-29 Minor-3):在途切换期间目标 profile 被删
  // (Settings 删除)→ await 完 setActiveModel 的 find-guard 会 no-op,
  // 但旧实现仍返回 stale profile 对象,ModelSwitcher 误 toast「已切换
  // 到 B」。修复:代际闸后复核 profile 仍存在,已删则返回 null。
  it("在途切换的目标被删除:落点作废返回 null,active 不变(不误报 toast)", async () => {
    useStore.setState({
      modelProfiles: [builtinModelProfile(), byokA, byokB],
    });
    const pending = new Map<string, (v: string | null) => void>();
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === "codex_runtime_prepare_switch") return {conversation_id:"selected",handoff_summary:null,summary_redactions:0};
      if (cmd === "secret_get") {
        const key = (args as { key: string }).key;
        return new Promise<string | null>((res) => pending.set(key, res));
      }
      return undefined;
    });
    // 切换 B 发起(在途,keychain 读挂起)
    const switchB = switchActiveModel("m_bbbb0002");
    // Settings 在读取窗口内删除了 B
    useStore.getState().removeModelProfile("m_bbbb0002");
    // 在途读取 resolve —— 目标已不存在:返回 null 且不投影
    pending.get(llmApiKeyName("m_bbbb0002"))?.("sk-b");
    expect(await switchB).toBeNull();
    expect(useStore.getState().activeModelId).toBe("builtin");
    expect(useStore.getState().llm.apiKey).toBe("");
  });

  it("已是 active / 未知 id:返回 null 且不动状态", async () => {
    mockKeychain();
    expect(await switchActiveModel("builtin")).toBeNull();
    expect(await switchActiveModel("m_nope0000")).toBeNull();
    expect(useStore.getState().activeModelId).toBe("builtin");
  });

  it("切回 builtin:不读 keychain,apiKey 清空", async () => {
    const keychain = mockKeychain({ [llmApiKeyName("m_aaaa0001")]: "sk-a" });
    await switchActiveModel("m_aaaa0001");
    invokeMock.mockClear();
    await switchActiveModel("builtin");
    const s = useStore.getState();
    expect(s.llm.provider).toBe("yunhou");
    expect(s.llm.apiKey).toBe("");
    expect(invokeMock.mock.calls.filter(([c]) => c === "secret_get")).toHaveLength(0);
    expect(keychain.size).toBe(1); // 未删 profile key
  });

  // PR #203 终审修复(2026-11-23):显式删除旧 m_ 条目的 await 窗口内,
  // 回落 legacy 的复制前移不得把专属 key 写回来 —— 旧源已摘时跳过同槽写。
  it("删除已摘旧源后迟到的切换回包:不复制前移、不投影(迟到的 legacy 读不得复写专属 key)", async () => {
    useStore.setState({ legacyChatProfiles: [byokA] });
    const pending = new Map<string, (v: string | null) => void>();
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === "codex_runtime_prepare_switch") return {conversation_id:"selected",handoff_summary:null,summary_redactions:0};
      if (cmd === "secret_get") {
        const key = (args as { key: string }).key;
        return new Promise<string | null>((res) => pending.set(key, res));
      }
      return undefined;
    });
    const sw = switchActiveModel("m_aaaa0001");
    // 先等旧单 key 已经在途，再删除来源。per-profile 缺失 → 续体再发起旧单 key 读取
    pending.get(llmApiKeyName("m_aaaa0001"))?.(null);
    await vi.waitFor(() => {
      expect(pending.has(SECRET_KEY_LLM_API_KEY)).toBe(true);
    });
    // 删除窗口:显式删除持票摘除旧源,并作废在途切换(beginModelLibraryMutation
    // 与 deleteProfile 同路径:bump switchGen + 围栏)。
    const endMutation = beginModelLibraryMutation();
    useStore.getState().setLegacyChatProfiles([]);
    endMutation();
    pending.get(SECRET_KEY_LLM_API_KEY)?.("sk-legacy");
    expect(await sw).toBeNull();
    // 关键断言:旧源已摘 → 复制前移没有发生(secret_set 零调用)
    expect(invokeMock.mock.calls.filter(([c]) => c === "secret_set")).toHaveLength(0);
    expect(useStore.getState().activeModelId).toBe("builtin");
  });

  // PR #203 终审修复(2026-11-23):迁移/保存/删除持票期间,复制前移拿不到
  // 同一旧 m_ 源的票 → 本次复制跳过(best-effort,下一切换重试),不竞争删除。
  it("删除持票期间发起的切换:回落仍可用(内存),但不复制前移写专属 key", async () => {
    useStore.setState({ legacyChatProfiles: [byokA] });
    const lease = acquireLegacyChatSource("m_aaaa0001");
    expect(lease).not.toBeNull();
    try {
      const keychain = mockKeychain({ [SECRET_KEY_LLM_API_KEY]: "sk-legacy" });
      const p = await switchActiveModel("m_aaaa0001");
      expect(p?.id).toBe("m_aaaa0001");
      expect(useStore.getState().llm.apiKey).toBe("sk-legacy");
      // 持票期间:同槽写被跳过,keychain 里没有复制前移
      expect(keychain.get(llmApiKeyName("m_aaaa0001"))).toBeUndefined();
      expect(keychain.get(SECRET_KEY_LLM_API_KEY)).toBe("sk-legacy");
    } finally {
      releaseLegacyChatSource(lease);
    }
    // 释放后下一切换重试复制前移
    await switchActiveModel("builtin");
    const p2 = await switchActiveModel("m_aaaa0001");
    expect(p2?.id).toBe("m_aaaa0001");
    expect(invokeMock.mock.calls.filter(([c]) => c === "secret_set").length).toBeGreaterThan(0);
  });
});

describe("profileDisplayName", () => {
  it("builtin 用 i18n 标签;byok 空 name 回落 model", () => {
    expect(profileDisplayName(builtinModelProfile(), "内置模型")).toBe("内置模型");
    // 2026-10-16(供应商分层 Task 13):v2 投影的 byok name 是 provider 名
    // (同 provider 多模型共享),显示带模型 id 才有区分度;name 缺省或
    // 恰等于 model 时不重复。
    expect(profileDisplayName(byokA, "内置模型")).toBe("DeepSeek 官方 (deepseek-chat)");
    expect(profileDisplayName({ ...byokA, name: "" }, "x")).toBe("deepseek-chat");
    expect(profileDisplayName({ ...byokA, name: "deepseek-chat" }, "x")).toBe("deepseek-chat");
  });
});
