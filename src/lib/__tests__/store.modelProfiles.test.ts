// 2026-08-29 模型一级公民(spec 2026-08-28-model-profiles-design):
// modelProfiles / activeModelId / setActiveModel / upsert / remove + v39 迁移。
import { describe, it, expect, beforeEach } from "vitest";
import {
  useStore,
  flushPersistedState,
  builtinModelProfile,
  type ModelProfile,
} from "../store";

const byokA: ModelProfile = {
  id: "m_aaaa0001",
  kind: "byok",
  name: "DeepSeek 官方",
  baseUrl: "https://api.deepseek.com/v1",
  model: "deepseek-chat",
  reasoningModel: "deepseek-chat",
  thinking: false,
  maxContextMessages: 50,
};

beforeEach(() => {
  localStorage.clear();
  useStore.setState({
    modelProfiles: [builtinModelProfile()],
    activeModelId: "builtin",
    // v43 统一模型库:镜像/旗标/内置可编辑字段的干净起点
    modelLibrarySynced: false,
    builtinModelSettings: { thinking: false, maxContextMessages: 50 },
    llm: {
      provider: "yunhou",
      baseUrl: "https://api.deepseek.com/v1",
      apiKey: "",
      model: "deepseek-v4-flash",
      reasoningModel: "deepseek-v4-flash",
      thinking: false,
      maxContextMessages: 50,
      decisionEnabled: true,
    },
  });
});

describe("初始状态", () => {
  it("新装:仅内置 profile,active = builtin", () => {
    const s = useStore.getState();
    expect(s.modelProfiles).toHaveLength(1);
    expect(s.modelProfiles[0].id).toBe("builtin");
    expect(s.modelProfiles[0].kind).toBe("builtin");
    expect(s.activeModelId).toBe("builtin");
  });
});

describe("setActiveModel 投影", () => {
  it("同供应商换模型也遵守回合边界，未分配新会话时清除旧线程和交接", () => {
    const a = { ...byokA, id: "p_aaaa0001:deepseek-chat" };
    const b = { ...byokA, id: "p_aaaa0001:other", model: "other" };
    useStore.setState({ modelProfiles: [a, b], activeModelId: a.id, currentConversationId: "c_a",
      pendingHandoffId: "h_a", pendingHandoffSummary: "old", llmStreaming: true });
    useStore.getState().setActiveModel(b.id, "");
    expect(useStore.getState()).toMatchObject({ activeModelId: a.id, currentConversationId: "c_a" });
    useStore.getState().setLLMStreaming(false);
    useStore.getState().setActiveModel(b.id, "");
    expect(useStore.getState()).toMatchObject({
      activeModelId: b.id, currentConversationId: "", pendingHandoffId: null, pendingHandoffSummary: null,
    });
  });

  it("切到 byok:llm 投影 provider/baseUrl/model/apiKey/thinking 等字段", () => {
    useStore.setState({ modelProfiles: [builtinModelProfile(), byokA] });
    useStore.getState().setActiveModel("m_aaaa0001", "sk-a");
    const s = useStore.getState();
    expect(s.activeModelId).toBe("m_aaaa0001");
    expect(s.llm.provider).toBe("openai-compatible");
    expect(s.llm.baseUrl).toBe("https://api.deepseek.com/v1");
    expect(s.llm.model).toBe("deepseek-chat");
    expect(s.llm.apiKey).toBe("sk-a");
  });

  it("切回 builtin:provider=yunhou,apiKey 清空", () => {
    useStore.setState({ modelProfiles: [builtinModelProfile(), byokA] });
    useStore.getState().setActiveModel("m_aaaa0001", "sk-a");
    useStore.getState().setActiveModel("builtin", "");
    const s = useStore.getState();
    expect(s.activeModelId).toBe("builtin");
    expect(s.llm.provider).toBe("yunhou");
    expect(s.llm.apiKey).toBe("");
  });

  it("未知 id:no-op", () => {
    useStore.getState().setActiveModel("m_nope0000", "sk-x");
    expect(useStore.getState().activeModelId).toBe("builtin");
    expect(useStore.getState().llm.provider).toBe("yunhou");
  });

  // v52(2026-09-22 快速决策层):decisionEnabled 是全局开关、不是
  // 条目级字段 —— setActiveModel 的 llm 全量重建必须把它带过去,
  // 否则切一次模型就把用户关掉的决策层静默打开。
  it("setActiveModel 全量重建 llm 时保留 decisionEnabled(全局开关不随切模型重置)", () => {
    useStore.setState({ modelProfiles: [builtinModelProfile(), byokA] });
    useStore.getState().setDecisionEnabled(false);
    useStore.getState().setActiveModel("m_aaaa0001", "sk-a");
    expect(useStore.getState().llm.decisionEnabled).toBe(false);
    useStore.getState().setActiveModel("builtin", "");
    expect(useStore.getState().llm.decisionEnabled).toBe(false);
  });
});

describe("upsertModelProfile / removeModelProfile", () => {
  it("upsert 新增与按 id 更新", () => {
    useStore.getState().upsertModelProfile(byokA);
    expect(useStore.getState().modelProfiles).toHaveLength(2);
    useStore.getState().upsertModelProfile({ ...byokA, name: "改名" });
    const s = useStore.getState();
    expect(s.modelProfiles).toHaveLength(2);
    expect(s.modelProfiles[1].name).toBe("改名");
  });

  it("remove 非 active byok:只删条目", () => {
    useStore.setState({ modelProfiles: [builtinModelProfile(), byokA] });
    useStore.getState().removeModelProfile("m_aaaa0001");
    expect(useStore.getState().modelProfiles).toHaveLength(1);
    expect(useStore.getState().activeModelId).toBe("builtin");
  });

  it("remove active byok:active 回退 builtin 并投影 llm", () => {
    useStore.setState({ modelProfiles: [builtinModelProfile(), byokA] });
    useStore.getState().setActiveModel("m_aaaa0001", "sk-a");
    useStore.getState().removeModelProfile("m_aaaa0001");
    const s = useStore.getState();
    expect(s.activeModelId).toBe("builtin");
    expect(s.llm.provider).toBe("yunhou");
    expect(s.llm.apiKey).toBe("");
  });

  // v52(2026-09-22 快速决策层):remove active 的回退路径同样全量重建
  // llm,decisionEnabled(全局开关)必须保留。
  it("remove active byok 回退内置时保留 decisionEnabled", () => {
    useStore.setState({ modelProfiles: [builtinModelProfile(), byokA] });
    useStore.getState().setDecisionEnabled(false);
    useStore.getState().setActiveModel("m_aaaa0001", "sk-a");
    useStore.getState().removeModelProfile("m_aaaa0001");
    expect(useStore.getState().llm.decisionEnabled).toBe(false);
  });

  it("builtin 不可删:no-op", () => {
    useStore.getState().removeModelProfile("builtin");
    expect(useStore.getState().modelProfiles).toHaveLength(1);
  });
});

describe("v39 迁移", () => {
  async function rehydrateWith(state: Record<string, unknown>, version: number) {
    localStorage.setItem("kaya", JSON.stringify({ state, version }));
    await useStore.persist.rehydrate();
  }

  it("v54(2026-09-28 内置模型选择器):旧 payload 缺 builtinChatModel → 补 \"\"(跟随默认);已有值保留", async () => {
    // 旧 payload(v53 及更早,无该字段)
    await rehydrateWith({ commanderConfirmMode: "ask" }, 53);
    expect(useStore.getState().builtinChatModel).toBe("");
    // 已有选择跨版本保留
    await rehydrateWith({ builtinChatModel: "kimi-k2" }, 53);
    expect(useStore.getState().builtinChatModel).toBe("kimi-k2");
  });

  it("v38 byok 用户(有配置痕迹):派生 byok profile 并设为 active", async () => {
    await rehydrateWith(
      {
        llm: {
          provider: "openai-compatible",
          baseUrl: "https://api.openai.com/v1",
          apiKey: "",
          model: "gpt-4o-mini",
          reasoningModel: "gpt-4o-mini",
          thinking: true,
          maxContextMessages: 80,
        },
      },
      38,
    );
    const s = useStore.getState();
    expect(s.modelProfiles).toHaveLength(2);
    expect(s.modelProfiles[0].id).toBe("builtin");
    const byok = s.modelProfiles[1];
    expect(byok.kind).toBe("byok");
    expect(byok.id).toMatch(/^m_[0-9a-f]{8}$/);
    expect(byok.baseUrl).toBe("https://api.openai.com/v1");
    expect(byok.model).toBe("gpt-4o-mini");
    expect(byok.thinking).toBe(true);
    expect(byok.maxContextMessages).toBe(80);
    // R2 评审修复(2026-08-29):迁移派生的 byok 带 legacyKeyFallback 标记
    // (legacy `llm_api_key` 回落资格);新建 profile 不带。
    expect(byok.legacyKeyFallback).toBe(true);
    expect(s.activeModelId).toBe(byok.id);
    // llm 快照不被迁移改写
    expect(s.llm.provider).toBe("openai-compatible");
  });

  it("v38 全默认用户:仅内置 profile,active=builtin,thinking/maxCtx 进内置条目", async () => {
    await rehydrateWith(
      {
        llm: {
          provider: "yunhou",
          baseUrl: "https://api.deepseek.com/v1",
          apiKey: "",
          model: "deepseek-v4-flash",
          reasoningModel: "deepseek-v4-flash",
          thinking: true,
          maxContextMessages: 66,
        },
      },
      38,
    );
    const s = useStore.getState();
    expect(s.modelProfiles).toHaveLength(1);
    expect(s.activeModelId).toBe("builtin");
    expect(s.modelProfiles[0].thinking).toBe(true);
    expect(s.modelProfiles[0].maxContextMessages).toBe(66);
  });

  it("v38 yunhou 但有自备配置痕迹:派生 byok 备用,active 仍 builtin", async () => {
    await rehydrateWith(
      {
        llm: {
          provider: "yunhou",
          baseUrl: "https://api.openai.com/v1",
          apiKey: "",
          model: "gpt-4o-mini",
          reasoningModel: "gpt-4o-mini",
          thinking: false,
          maxContextMessages: 50,
        },
      },
      38,
    );
    const s = useStore.getState();
    expect(s.modelProfiles).toHaveLength(2);
    expect(s.activeModelId).toBe("builtin");
    // R2:派生的备用 byok 同样带 legacyKeyFallback 标记
    expect(s.modelProfiles[1].legacyKeyFallback).toBe(true);
  });

  it("v39 payload 原样保留;activeModelId 损坏回落 builtin;builtin 缺失补首位", async () => {
    await rehydrateWith(
      {
        modelProfiles: [{ ...byokA }],
        activeModelId: "m_gone0000",
      },
      38, // version 38 + 有 modelProfiles:防御「降版再升版」残留
    );
    const s = useStore.getState();
    expect(s.modelProfiles[0].id).toBe("builtin"); // 补回首位
    expect(s.modelProfiles[1].id).toBe("m_aaaa0001");
    expect(s.activeModelId).toBe("builtin"); // 损坏 id 回落
    // R2:已有持久化列表原样保留 —— 未带标记的条目不被补标
    expect(s.modelProfiles[1].legacyKeyFallback).toBeUndefined();
  });

  it("partialize:未同步统一库时落盘 legacyChatProfiles(上推失败的重试来源)", () => {
    useStore.setState({
      modelProfiles: [builtinModelProfile(), byokA],
      legacyChatProfiles: [byokA],
      activeModelId: "m_aaaa0001",
      modelLibrarySynced: false,
    });
    useStore.getState().setLLMConfig({ apiKey: "sk-inmem" });
    flushPersistedState();
    const persisted = JSON.parse(localStorage.getItem("kaya")!);
    // R11:镜像永不落盘(它会被 boot 的库重读整批换掉),重试素材走专用字段
    expect(persisted.state.modelProfiles).toBeUndefined();
    expect(persisted.state.legacyChatProfiles).toHaveLength(1);
    expect(persisted.state.legacyChatProfiles[0].id).toBe("m_aaaa0001");
    expect(persisted.state.activeModelId).toBe("m_aaaa0001");
    expect(persisted.state.llm.apiKey).toBe("");
    expect(persisted.version).toBe(72);
  });

  it("partialize:已同步统一库后 legacyChatProfiles 不再落盘(库是唯一事实源)", () => {
    useStore.setState({
      modelProfiles: [builtinModelProfile(), byokA],
      legacyChatProfiles: [],
      activeModelId: "m_aaaa0001",
      modelLibrarySynced: true,
      builtinModelSettings: { thinking: true, maxContextMessages: 20 },
    });
    flushPersistedState();
    const persisted = JSON.parse(localStorage.getItem("kaya")!);
    expect(persisted.state.modelProfiles).toBeUndefined();
    expect(persisted.state.legacyChatProfiles).toBeUndefined();
    expect(persisted.state.activeModelId).toBe("m_aaaa0001");
    expect(persisted.state.modelLibrarySynced).toBe(true);
    expect(persisted.state.builtinModelSettings).toEqual({
      thinking: true,
      maxContextMessages: 20,
    });
    expect(persisted.version).toBe(72);
  });

  it("upsertModelProfile(builtin) 同步写 builtinModelSettings(重启后不丢)", () => {
    useStore.getState().upsertModelProfile(builtinModelProfile(true, 12));
    flushPersistedState();
    const persisted = JSON.parse(localStorage.getItem("kaya")!);
    expect(persisted.state.builtinModelSettings).toEqual({
      thinking: true,
      maxContextMessages: 12,
    });
  });

  it("v43 已同步用户再走 migrate:不派生幽灵 byok 条目,activeModelId 原样保留", async () => {
    await rehydrateWith(
      {
        modelProfiles: [builtinModelProfile(), byokA],
        activeModelId: "m_aaaa0001",
        modelLibrarySynced: true,
      },
      42, // 版本落后触发 migrate,但旗标已 true
    );
    const s = useStore.getState();
    expect(s.modelProfiles).toHaveLength(1);
    expect(s.modelProfiles[0].id).toBe("builtin");
    expect(s.activeModelId).toBe("m_aaaa0001");
  });

  // v43 R11 评审修复:上推重试素材必须是**独立字段**。早先拿 modelProfiles
  // 兼任,而镜像会被 boot 的库重读整批换掉,上推失败后下一次 persist 就把
  // 原始 baseUrl/model 抹掉 —— 用户数据永久丢失。
  it("v42 payload 升级:byok 子集抄进 legacyChatProfiles(镜像之外的重试素材)", async () => {
    await rehydrateWith(
      {
        modelProfiles: [builtinModelProfile(), byokA],
        activeModelId: "m_aaaa0001",
        llm: { provider: "openai-compatible", model: "deepseek-chat" },
      },
      42,
    );
    const s = useStore.getState();
    expect(s.legacyChatProfiles.map((p) => p.id)).toEqual(["m_aaaa0001"]);
    expect(s.legacyChatProfiles[0].baseUrl).toBe("https://api.deepseek.com/v1");
    expect(s.modelLibrarySynced).toBe(false);
  });

  it("v43 payload(已有 legacyChatProfiles)再 migrate:不重跑 llm 派生、素材沿用", async () => {
    await rehydrateWith(
      {
        // 镜像落盘已是「库派生结果」(空库 → 只剩内置),llm 快照还在
        modelProfiles: [builtinModelProfile()],
        legacyChatProfiles: [byokA],
        activeModelId: "m_aaaa0001",
        modelLibrarySynced: false,
        llm: {
          provider: "openai-compatible",
          baseUrl: "https://api.deepseek.com/v1",
          model: "deepseek-chat",
        },
      },
      43,
    );
    const s = useStore.getState();
    // 关键:绝不能从 llm 再派生一个**新随机 id**的幽灵 byok 条目
    expect(s.legacyChatProfiles.map((p) => p.id)).toEqual(["m_aaaa0001"]);
    expect(s.modelProfiles.map((p) => p.id)).toEqual(["builtin"]);
    expect(s.activeModelId).toBe("m_aaaa0001");
  });
});
