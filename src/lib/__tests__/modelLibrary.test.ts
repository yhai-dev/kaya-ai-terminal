import {
  __resetProviderCatalogCacheForTests,
  __setProviderCatalogCacheForTests,
} from "../providerCatalog";
// 2026-09-10 统一模型库(Task 2);2026-10-16 供应商分层 Task 11:镜像换
// v2(ModelProvider / ProviderModel;providerModelToProfile 投影四分支)、
// invoke 包装 wire 形状、运行时镜像加载、旧 chat profile 一次性上推。
import { describe, it, expect, beforeEach, vi } from "vitest";
import {
  builtinModelProfile,
  useStore,
  type ModelProfile,
} from "../store";
import {
  formatContextWindow,
  gatewayOpenAiSlices,
  parseContextWindowTokens,
  modelLibraryDelete,
  modelLibraryEditorGet,
  modelLibraryFetchModels,
  modelLibraryList,
  modelLibrarySync,
  modelLibraryUpsert,
  modelProtocolCovers,
  profileProviderId,
  profileToChatEndpoint,
  profileToProvider,
  providerModelToProfile,
  providersToProfiles,
  visionOf,
  wireOf,
  type ModelProvider,
  type ProviderModel,
} from "../modelLibrary";
import {
  captureModelActivation,
  loadModelLibraryIntoStore,
  migrateChatProfilesToLibrary,
} from "../modelProfiles";
import {
  initSecretsFromKeychain,
  llmApiKeyName,
  SECRET_KEY_LLM_API_KEY,
  acquireLegacyChatSource,
  releaseLegacyChatSource,
} from "../secrets";
import { invokeMock } from "../../test/setup";

/** v2 provider fixture:chat 切片(不带 model)+ 单模型。 */
function provider(over: Partial<ModelProvider> = {}): ModelProvider {
  return {
    id: "p_aaaa0001",
    name: "DeepSeek",
    chat: {
      base_url: "https://api.deepseek.com/v1",
      reasoning_model: "deepseek-reasoner",
      thinking: "auto",
      max_context_messages: 66,
    },
    anthropic: null,
    openai: null,
    models: [{ id: "deepseek-chat" }],
    ...over,
  };
}

const byokA: ModelProfile = {
  id: "m_aaaa0001",
  kind: "byok",
  name: "DeepSeek 官方",
  baseUrl: "https://api.deepseek.com/v1",
  model: "deepseek-chat",
  reasoningModel: "deepseek-chat",
  thinking: true,
  maxContextMessages: 50,
  legacyKeyFallback: true,
};

const byokB: ModelProfile = {
  id: "m_bbbb0002",
  kind: "byok",
  name: "OpenAI",
  baseUrl: "https://api.openai.com/v1",
  model: "gpt-4o-mini",
  reasoningModel: "",
  thinking: false,
  maxContextMessages: 30,
};

/** keychain + model_library_* 的统一 invoke 假实现。 */
function mockBackend(
  initial: Record<string, string> = {},
  listProviders: ModelProvider[] = [],
) {
  const keychain = new Map<string, string>(Object.entries(initial));
  const upserts: Array<{ provider: ModelProvider; apiKey: string | null; clearApiKey: boolean }> = [];
  const calls: string[] = [];
  invokeMock.mockImplementation(async (cmd, args) => {
    calls.push(cmd);
    const a = (args ?? {}) as {
      key?: string;
      value?: string;
      provider?: ModelProvider;
      apiKey?: string | null;
      clearApiKey?: boolean;
      id?: string;
    };
    if (cmd === "secret_get") return keychain.get(a.key!) ?? null;
    if (cmd === "secret_set") {
      keychain.set(a.key!, a.value!);
      return undefined;
    }
    if (cmd === "secret_delete") {
      keychain.delete(a.key!);
      return undefined;
    }
    if (cmd === "model_library_list") return listProviders;
    if (cmd === "model_library_editor_get") {
      const saved = listProviders.find((p) => p.id === (args as { providerId: string }).providerId);
      return { provider: saved, revision: "legacy-v2", excluded_model_ids: [] };
    }
    if (cmd === "model_library_upsert") {
      upserts.push({
        provider: a.provider!,
        apiKey: a.apiKey ?? null,
        clearApiKey: a.clearApiKey === true,
      });
      // 2026-10-16 Task 6 起生产 wire 形状:{providers, warnings}(warnings
      // 是收敛警告 sentinel,成功时携带;这里恒空)。
      return { providers: listProviders, warnings: [] };
    }
    if (cmd === "model_library_delete") return [];
    return undefined;
  });
  return { keychain, upserts, calls };
}

beforeEach(() => {
  localStorage.clear();
  invokeMock.mockReset();
  useStore.setState({
    modelProfiles: [builtinModelProfile()],
    activeModelId: "builtin",
    removedChatModelId: null,
    llm: { ...useStore.getInitialState().llm, model: "deepseek-chat" },
    currentConversationId: "",

    pendingHandoffSummary: null,
    pendingHandoffId: null,
    modelLibrarySynced: false,
    legacyChatProfiles: [],
    builtinModelSettings: { thinking: false, maxContextMessages: 50 },
  });
});

describe("providerModelToProfile(Chat 消费能力推导,四分支)", () => {
  it("① chat 端点可用且 protocols 覆盖 chat:字段全量映射,id = <p_id>:<model_id>", () => {
    const p = providerModelToProfile(provider(), provider().models[0])!;
    expect(p.id).toBe("p_aaaa0001:deepseek-chat");
    expect(p.kind).toBe("byok");
    expect(p.name).toBe("DeepSeek");
    expect(p.baseUrl).toBe("https://api.deepseek.com/v1");
    expect(p.model).toBe("deepseek-chat");
    expect(p.reasoningModel).toBe("deepseek-reasoner");
    expect(p.thinking).toBe(true); // "auto" → 开
    expect(p.maxContextMessages).toBe(66);
  });

  it('thinking "off" → false', () => {
    const pv = provider({ chat: { ...provider().chat!, thinking: "off" } });
    expect(providerModelToProfile(pv, pv.models[0])!.thinking).toBe(false);
  });

  it("② 无 chat 有 openai 且模型覆盖 openai:回退 openai 端点,附加字段取默认", () => {
    const pv = provider({
      chat: null,
      openai: { base_url: "https://api.openai.com/v1" },
    });
    const p = providerModelToProfile(pv, pv.models[0])!;
    expect(p.baseUrl).toBe("https://api.openai.com/v1");
    expect(p.model).toBe("deepseek-chat");
    expect(p.reasoningModel).toBe("");
    expect(p.thinking).toBe(false);
    expect(p.maxContextMessages).toBe(50);
  });

  it("③ 两个端点都缺 / 都不可用 → null;providersToProfiles 过滤掉", () => {
    const bare = provider({ chat: null });
    expect(providerModelToProfile(bare, bare.models[0])).toBeNull();
    expect(providersToProfiles([bare, provider()])).toHaveLength(1);
  });

  it("anthropic-only 的 provider 对 Chat 不可见", () => {
    const pv = provider({
      chat: null,
      anthropic: { base_url: "https://api.kimi.com/coding" },
    });
    expect(providerModelToProfile(pv, pv.models[0])).toBeNull();
  });

  it("④ protocols 不含 chat(显式归属 anthropic)→ chat 分支不成立,双缺 → null", () => {
    const pv = provider();
    const m = { id: "deepseek-chat", protocols: ["anthropic"] };
    expect(providerModelToProfile(pv, m)).toBeNull();
  });

  it("protocols 仅 chat 归属的模型也覆盖 openai 回退(与 Rust model_protocol_covers 同口径)", () => {
    const pv = provider({
      chat: null,
      openai: { base_url: "https://api.openai.com/v1" },
    });
    const m = { id: "deepseek-chat", protocols: ["chat"] };
    expect(providerModelToProfile(pv, m)!.baseUrl).toBe("https://api.openai.com/v1");
  });

  it("模型级停用(enabled === false)→ null(视同缺席,值保留)", () => {
    const pv = provider();
    expect(providerModelToProfile(pv, { id: "deepseek-chat", enabled: false })).toBeNull();
  });

  // 2026-10-27(OpenAI ChatGPT 订阅):`openai-chatgpt` preset 只服务四家
  // Agent 经网关的 Responses 适配 —— **不是** kaya 内置 Chat profile
  // (kaya 自身说 Chat Completions,ChatGPT backend 只说 Responses,且
  // 强制账号身份头)。故该 preset 的模型在 Chat 的模型列表里不可见。
  it("openai-chatgpt preset 不作为 kaya 内置 Chat profile(返回 null)", () => {
    __setProviderCatalogCacheForTests([{ id: "openai-chatgpt", upstream_flavor: "chatgpt_responses", name: "Test", family: "openai", api: null, endpoints: {}, models: [], auth_kinds: ["oauth"], hidden: false }]);
    const pv = provider({
      preset_id: "openai-chatgpt",
      chat: { ...provider().chat!, base_url: "https://chatgpt.com/backend-api/codex" },
      openai: { base_url: "https://chatgpt.com/backend-api/codex" },
      models: [{ id: "gpt-6-astra" }],
    });
    expect(providerModelToProfile(pv, pv.models[0])).toBeNull();
    expect(providersToProfiles([pv])).toHaveLength(0);
  });

  // 判据只认 ChatGPT preset —— 其他 OpenAI / Responses-only provider 不变。
  it("其他 OpenAI / Responses-only provider 不受影响", () => {
    __setProviderCatalogCacheForTests([]); // 已知目录没有特殊契约
    const pv = provider({
      preset_id: "openai",
      chat: null,
      openai: { base_url: "https://api.openai.com/v1" },
    });
    expect(providerModelToProfile(pv, pv.models[0])!.baseUrl).toBe(
      "https://api.openai.com/v1",
    );
  });

  // 2026-09-18(E53):停用切片视同缺席 —— chat 停用回退 openai;两者都停用
  // → 对 Chat 不可见(但字段值保留,重新启用即恢复)。
  it("停用的切片视同缺席:chat 停用回退 openai,全停用 → null(E53)", () => {
    const chatOff = provider({
      chat: { ...provider().chat!, enabled: false },
      openai: { base_url: "https://api.openai.com/v1" },
    });
    const p = providerModelToProfile(chatOff, chatOff.models[0])!;
    expect(p.baseUrl).toBe("https://api.openai.com/v1");

    const allOff = provider({
      chat: { ...provider().chat!, enabled: false },
      openai: { base_url: "https://api.openai.com/v1", enabled: false },
    });
    expect(providerModelToProfile(allOff, allOff.models[0])).toBeNull();
    // 重新启用即恢复(值没被销毁,这正是 E53 的核心)。
    const reenabled = providerModelToProfile(provider(), provider().models[0]);
    expect(reenabled!.baseUrl).toBe("https://api.deepseek.com/v1");
  });

  it("端点存在但 base_url trim 后为空 → 不可用(与 Rust usable_v2 同口径)", () => {
    const pv = provider({ chat: { ...provider().chat!, base_url: "   " } });
    expect(providerModelToProfile(pv, pv.models[0])).toBeNull();
  });

  it("一个 provider 的多个模型各产一条 profile", () => {
    const pv = provider({
      models: [{ id: "deepseek-flash" }, { id: "deepseek-v4-pro" }],
    });
    const profiles = providersToProfiles([pv]);
    expect(profiles.map((p) => p.id)).toEqual([
      "p_aaaa0001:deepseek-flash",
      "p_aaaa0001:deepseek-v4-pro",
    ]);
  });
});

describe("modelProtocolCovers(协议归属判定,Rust 镜像)", () => {
  it("缺省 / 空数组 = 全覆盖;openai 接受 chat 归属;反之不行", () => {
    expect(modelProtocolCovers({ id: "m" }, "chat")).toBe(true);
    expect(modelProtocolCovers({ id: "m", protocols: [] }, "anthropic")).toBe(true);
    expect(modelProtocolCovers({ id: "m", protocols: ["chat"] }, "openai")).toBe(true);
    expect(modelProtocolCovers({ id: "m", protocols: ["openai"] }, "chat")).toBe(false);
    expect(modelProtocolCovers({ id: "m", protocols: ["anthropic"] }, "openai")).toBe(false);
  });
});

describe("profileProviderId(compound id 回解析)", () => {
  it("按第一个冒号切(模型 id 可含冒号);裸 id 原样返回", () => {
    expect(profileProviderId("p_aaaa0001:deepseek-chat")).toBe("p_aaaa0001");
    expect(profileProviderId("p_aaaa0001:openai/gpt-4o:free")).toBe("p_aaaa0001");
    expect(profileProviderId("m_aaaa0001")).toBe("m_aaaa0001");
    expect(profileProviderId("builtin")).toBe("builtin");
  });
});

describe("profileToChatEndpoint(上推方向;v2 起不带 model)", () => {
  it('chat 切片字段映射(thinking "auto" 有损:→ "on");model 归 models 层', () => {
    const p = providerModelToProfile(provider(), provider().models[0])!;
    const back = profileToChatEndpoint(p);
    // ModelProfile.thinking 是布尔,没有 "auto" 语义 —— 往返成 "on"
    // (spec 已接受:回退/往返只保证可用性,不保证原样)。
    expect(back).toEqual({ ...provider().chat!, thinking: "on" });
  });

  it("thinking 布尔 → on/off;空 reasoningModel → null", () => {
    expect(profileToChatEndpoint(byokB)).toEqual({
      base_url: "https://api.openai.com/v1",
      reasoning_model: null,
      thinking: "off",
      max_context_messages: 30,
    });
  });
});

describe("profileToProvider(旧 chat profile → 库 provider 形状)", () => {
  it("仅 chat 切片 + 单模型;legacy_entry_id 定格为旧 profile id", () => {
    const pv = profileToProvider(byokB);
    expect(pv.id).toBe("m_bbbb0002");
    expect(pv.name).toBe("OpenAI");
    expect(pv.chat).toEqual(profileToChatEndpoint(byokB));
    expect(pv.anthropic).toBeNull();
    expect(pv.openai).toBeNull();
    expect(pv.legacy_entry_id).toBe("m_bbbb0002");
    expect(pv.models).toEqual([
      { id: "gpt-4o-mini", vision: "auto", protocols: ["chat"] },
    ]);
  });

  it("空 name 回落 model 作显示名;vision 缺省 auto", () => {
    const pv = profileToProvider({ ...byokB, name: "", vision: "off" });
    expect(pv.name).toBe("gpt-4o-mini");
    expect(pv.models[0].vision).toBe("off");
  });
});

describe("invoke 包装 wire 形状", () => {
  it("modelLibraryList:无参数", async () => {
    const { calls } = mockBackend();
    await modelLibraryList();
    expect(calls).toEqual(["model_library_list"]);
  });

  it("modelLibrarySync:无参数，逐 Agent 失败由 Rust 命令 reject", async () => {
    const { calls } = mockBackend();
    await modelLibrarySync();
    expect(calls).toEqual(["model_library_sync"]);
  });

  it("modelLibrarySync:传 agentId 时按 agent 作用域同步", async () => {
    mockBackend();
    await modelLibrarySync("claude-code");
    expect(invokeMock).toHaveBeenCalledWith("model_library_sync", {
      agent_id: "claude-code",
    });
  });

  it("modelLibraryUpsert:扁平 provider + apiKey(null 显式传)+ clearApiKey 缺省 false", async () => {
    mockBackend();
    await modelLibraryUpsert(provider(), { kind: "create" });
    expect(invokeMock).toHaveBeenCalledWith("model_library_upsert", {
      provider: provider(),
      edit: { kind: "create" },
      apiKey: null,
      clearApiKey: false,
    });
  });

  it("modelLibraryUpsert:两个 effective 计算字段都不得回传 Rust", async () => {
    const { upserts } = mockBackend();
    await modelLibraryUpsert(
      provider({
        models: [
          {
            id: "reasoner",
            thinking: true,
            effective_thinking: true,
            thinking_efforts: ["low", "high"],
            effective_thinking_efforts: ["low", "high"],
          },
        ],
      }), { kind: "create" },
    );
    expect(upserts[0]?.provider.models[0]).toEqual({
      id: "reasoner",
      thinking: true,
      thinking_efforts: ["low", "high"],
    });
  });

  // 2026-09-10 agent 绑定 spec §4.4:「清 key」这个意图必须由 upsert 的
  // clearApiKey 表达(Rust 侧同步在 upsert 内部跑,key 必须先落定)。
  it("modelLibraryUpsert:clearApiKey 显式传 true 时透传", async () => {
    mockBackend();
    await modelLibraryUpsert(provider(), { kind: "update", expected_revision: "legacy-v2", restore_model_ids: [] }, null, true);
    expect(invokeMock).toHaveBeenCalledWith("model_library_upsert", {
      provider: provider(),
      edit: { kind: "update", expected_revision: "legacy-v2", restore_model_ids: [] },
      apiKey: null,
      clearApiKey: true,
    });
  });

  // 2026-10-16 Task 6:upsert 返回 {providers, warnings} —— warnings(收敛
  // 警告 sentinel)必须原样透传给调用方上屏,不能被包装层吞掉。
  it("modelLibraryUpsert:返回 {providers, warnings} 原样透传", async () => {
    const providers = [provider()];
    invokeMock.mockImplementation(async (cmd) =>
      cmd === "model_library_upsert"
        ? { providers, warnings: ["agent_model_catalog_warning:no_binary"] }
        : undefined,
    );
    const res = await modelLibraryUpsert(provider(), { kind: "create" });
    expect(res.providers).toEqual(providers);
    expect(res.warnings).toEqual(["agent_model_catalog_warning:no_binary"]);
  });

  // 2026-10-22(review F4-6):`effective_thinking` 是 Rust 读路径算出的
  // **计算字段**,契约是「只读展示,不得回写」。写库漏斗统一剥掉它 ——
  // 用户显式声明 `thinking`(含显式 false)必须保留。
  it("modelLibraryUpsert:计算字段 effective_thinking 被剥掉,thinking 显式声明保留", async () => {
    const { upserts } = mockBackend();
    await modelLibraryUpsert(
      provider({
        models: [
          { id: "deepseek-chat", thinking: false, effective_thinking: true },
        ],
      }), { kind: "create" },
    );
    const row = upserts[0].provider.models[0]!;
    expect("effective_thinking" in row).toBe(false);
    expect(row.thinking).toBe(false);
  });

  it("modelLibraryDelete:扁平 id", async () => {
    mockBackend();
    await modelLibraryDelete("p_aaaa0001", "legacy-v2");
    expect(invokeMock).toHaveBeenCalledWith("model_library_delete", {
      id: "p_aaaa0001",
      expectedRevision: "legacy-v2",
    });
  });

  it("editor get 只按 providerId 读取快照", async () => {
    const snapshot = { provider: provider(), revision: "legacy-v2", excluded_model_ids: [] };
    invokeMock.mockResolvedValueOnce(snapshot);
    expect(await modelLibraryEditorGet("p_aaaa0001")).toEqual(snapshot);
    expect(invokeMock).toHaveBeenCalledWith("model_library_editor_get", { providerId: "p_aaaa0001" });
  });

  it("发现回包只含候选、版本与脱敏计数", async () => {
    const result = { status: "online", provider_id: "p_aaaa0001", revision: "legacy-v2", model_ids: ["new"],
      fetched_at: "2026-11-22T00:00:00Z", error: null, skipped_secret_ids: 2 };
    invokeMock.mockResolvedValueOnce(result);
    expect(await modelLibraryFetchModels("p_aaaa0001")).toEqual(result);
    expect(invokeMock).toHaveBeenCalledWith("model_library_fetch_models", { providerId: "p_aaaa0001" });
  });
});

describe("loadModelLibraryIntoStore", () => {
  it("内置条目恒在首位,库 provider 的模型按顺序跟在后面(compound id)", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "model_library_list") {
        return [
          provider(),
          provider({
            id: "p_bbbb0002",
            name: "Kimi",
            chat: null,
            openai: { base_url: "https://api.kimi.com/v1" },
            models: [{ id: "k2" }],
          }),
        ];
      }
      return undefined;
    });
    await loadModelLibraryIntoStore();
    const list = useStore.getState().modelProfiles;
    expect(list.map((p) => p.id)).toEqual([
      "builtin",
      "p_aaaa0001:deepseek-chat",
      "p_bbbb0002:k2",
    ]);
  });

  it("内置条目的可编辑字段从 builtinModelSettings 带入", async () => {
    invokeMock.mockResolvedValue([]);
    useStore.setState({
      builtinModelSettings: { thinking: true, maxContextMessages: 12 },
    });
    await loadModelLibraryIntoStore();
    const b = useStore.getState().modelProfiles[0];
    expect(b.id).toBe("builtin");
    expect(b.thinking).toBe(true);
    expect(b.maxContextMessages).toBe(12);
  });

  it("较早发起的 List 迟到时不能覆盖更新的镜像", async () => {
    let release!: (providers: ModelProvider[]) => void;
    let reads = 0;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd !== "model_library_list") return [];
      if (reads++ === 0) return new Promise<ModelProvider[]>((resolve) => { release = resolve; });
      return [provider({ models: [{ id: "keep" }] })];
    });
    const old = loadModelLibraryIntoStore();
    await loadModelLibraryIntoStore();
    release([provider({ models: [{ id: "keep" }, { id: "old" }] })]);
    await old;
    expect(useStore.getState().modelLibraryProviders[0].models.map((m) => m.id)).toEqual(["keep"]);
  });

  it("等待旧 active key 时，新 List 删除的模型不能被旧回读重新激活", async () => {
    let release!: (key: string) => void;
    let started!: () => void;
    const keyStarted = new Promise<void>((resolve) => { started = resolve; });
    let reads = 0;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "model_library_list") return reads++ === 0
        ? [provider({ legacy_entry_id: "m_aaaa0001" })] : [];
      if (cmd === "secret_get") return new Promise<string>((resolve) => { release = resolve; started(); });
      return [];
    });
    useStore.setState({ activeModelId: "m_aaaa0001" });
    const old = loadModelLibraryIntoStore();
    await keyStarted;
    await loadModelLibraryIntoStore();
    release("synthetic-key");
    await old;
    expect(useStore.getState().activeModelId).toBe("m_aaaa0001");
    expect(useStore.getState().modelProfiles.some((p) => p.id === "m_aaaa0001")).toBe(false);
    expect(useStore.getState().modelLibraryProviders).toEqual([]);
  });

  it.each([false, true])("保存后重读拒绝或未知（凭据已改=%s）不恢复旧 Key", async (changed) => {
    const p = provider();
    useStore.getState().setModelLibrary([p], [builtinModelProfile(), ...providersToProfiles([p])]);
    const id = `${p.id}:${p.models[0].id}`;
    useStore.getState().setActiveModel(id, "stale-synthetic-key");
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "model_library_list") return [p];
      if (cmd === "secret_get") throw changed ? "keychain unavailable" : "model_provider_credential_update_incomplete";
      return [];
    });
    await loadModelLibraryIntoStore({ edit: { ...captureModelActivation(), providerId: p.id, activate: false, preserveCurrentKey: !changed } });
    expect(useStore.getState().llm.apiKey).toBe("");
    expect(useStore.getState().activeModelId).toBe(id);
  });

  it("读取失败:沿用当前镜像,不抛出", async () => {
    invokeMock.mockRejectedValue(new Error("ipc down"));
    useStore.setState({
      modelProfiles: [builtinModelProfile(), byokA],
      activeModelId: byokA.id,
      currentConversationId: "conv-catalog-outage",
    });
    await loadModelLibraryIntoStore();
    expect(useStore.getState().modelProfiles).toHaveLength(2);
    expect(useStore.getState().activeModelId).toBe(byokA.id);
    expect(useStore.getState().currentConversationId).toBe("conv-catalog-outage");
    expect(invokeMock).not.toHaveBeenCalledWith(
      "codex_runtime_prepare_switch",
      expect.anything(),
    );
  });

  // v43 R11 评审修复:上推失败的旧 chat profile 必须并回镜像 —— 否则
  // 「上推失败 → 镜像被库派生结果(空)换掉」会让用户在 Chat 里凭空少掉
  // 自己的模型,连重试的机会都没有。v2:去重锚点是 provider.legacy_entry_id。
  it("未上推的 legacyChatProfiles 并回镜像;库里已有(legacy_entry_id 命中)以库为准", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "model_library_list") {
        // 库里已有由 m_aaaa0001 迁来的 provider(legacy_entry_id 定格)→
        // 旧 profile byokA 不重复并回。
        return [provider({ legacy_entry_id: "m_aaaa0001" })];
      }
      return undefined;
    });
    useStore.setState({
      legacyChatProfiles: [
        byokA, // 库里已有(legacy_entry_id = m_aaaa0001)→ 不重复
        byokB, // 库里没有 → 并回
      ],
    });
    await loadModelLibraryIntoStore();
    const ids = useStore.getState().modelProfiles.map((p) => p.id);
    expect(ids).toEqual(["builtin", "p_aaaa0001:deepseek-chat", "m_bbbb0002"]);
    // 并回的是库派生的那份(name=DeepSeek 取自库 provider)
    expect(useStore.getState().modelProfiles[1].name).toBe("DeepSeek");
  });

  // 2026-10-16 Task 11:v1→v2 迁移后 activeModelId 可能还是旧 entry id
  // (m_…,compound id 里没有它)—— 经 provider.legacy_entry_id 反查愈合到
  // 新 profile id;查不到回退内置(与 removeModelProfile 的删 active 先例同)。
  it("activeModelId 是 v1 旧 entry id:经 legacy_entry_id 愈合到 compound profile id", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "model_library_list") {
        return [provider({ legacy_entry_id: "m_aaaa0001" })];
      }
      if (cmd === "secret_get") return "sk-1";
      return undefined;
    });
    useStore.setState({ activeModelId: "m_aaaa0001" });
    await loadModelLibraryIntoStore();
    const st = useStore.getState();
    expect(st.activeModelId).toBe("p_aaaa0001:deepseek-chat");
    expect(st.llm.apiKey).toBe("sk-1");
    expect(st.llm.model).toBe("deepseek-chat");
  });

  it("旧 profile 愈合保留恢复中的 conversation 并仅校验目标模型", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "model_library_list") {
        return [provider({ legacy_entry_id: "m_aaaa0001" })];
      }
      if (cmd === "secret_get") return "sk-1";
      if (cmd === "codex_runtime_prepare_switch") {
        return {
          conversation_id: "c_rotated",
          handoff_summary: "must-not-be-carried",
          handoff_id: "handoff-rotated",
          summary_redactions: 0,
        };
      }
      return undefined;
    });
    useStore.setState({
      activeModelId: "m_aaaa0001",
      currentConversationId: "conv",

    });

    await loadModelLibraryIntoStore();

    const st = useStore.getState();
    expect(st.activeModelId).toBe("p_aaaa0001:deepseek-chat");
    expect(st.currentConversationId).toBe("conv");
    expect(st.pendingHandoffSummary).toBeNull();
    expect(st.pendingHandoffId).toBeNull();
    expect(invokeMock).toHaveBeenCalledWith("codex_runtime_prepare_switch", {
      args: {
        old_conversation_id: "conv",
        target_runtime: "codex",
        target_model: {
          builtin: false,
          provider_id: "p_aaaa0001",
          model_id: "deepseek-chat",
        },
        carry_summary: false,
        validate_only: true,
      },
    });
  });

  it.each([
    ["boot", "selected"], ["boot", "missing"], ["edit", "selected"], ["edit", "missing"],
  ] as const)("已消费旧来源时 %s 按迁移前快照 %s 精确愈合", async (entry, model) => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "codex_runtime_prepare_switch") return { conversation_id:"live",handoff_summary:null,summary_redactions:0 };
      if (cmd === "model_library_list") return [provider({
        legacy_entry_id: "m_aaaa0001", models: [{ id: "first" }, { id: "selected" }],
      })];
      return undefined;
    });
    useStore.setState({
      activeModelId: "m_aaaa0001",
      legacyChatProfiles: [],
      modelLibrarySynced: true,
      currentConversationId: "live",
      llm: { ...useStore.getState().llm, model },
    });

    if (entry === "edit") {
      await loadModelLibraryIntoStore({ edit: {
        ...captureModelActivation(), providerId: "p_aaaa0001", activate: true, preserveCurrentKey: true,
      } });
    } else {
      await loadModelLibraryIntoStore({ preserveConversation: true });
    }

    expect(useStore.getState().activeModelId).toBe(model === "selected" ? "p_aaaa0001:selected" : "m_aaaa0001");
    expect(useStore.getState().llm.model).toBe(model);
    expect(useStore.getState().currentConversationId).toBe("live");
  });

  it("已认领 live turn 时，旧 profile 同源愈合不旋转会话或重新校验运行时", async () => {
    const current = provider({ legacy_entry_id: "m_aaaa0001", models: [{ id: "first" }, { id: "selected" }] });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "model_library_list") return [current];
      if (cmd === "secret_get") return "fixture-key";
      return undefined;
    });
    useStore.setState({
      activeModelId: "m_aaaa0001",
      legacyChatProfiles: [],
      modelLibrarySynced: true,
      currentConversationId: "live",

      llmStreaming: true,
      llm: { ...useStore.getState().llm, model: "selected" },
    });
    try {
      await expect(loadModelLibraryIntoStore({ preserveConversation: true })).resolves.toBe("published");
      expect(useStore.getState()).toMatchObject({
        activeModelId: "p_aaaa0001:selected", currentConversationId: "live", llmStreaming: true,
      });
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "codex_runtime_prepare_switch")).toEqual([]);
    } finally {
      useStore.setState({ llmStreaming: false });
    }
  });

  it("启动读取目录暂缺 active profile 时保留原选择和恢复会话", async () => {
    const current = {
      ...providersToProfiles([provider()])[0]!,
    };
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "model_library_list") return [];
      if (cmd === "codex_runtime_prepare_switch") {
        return {
          conversation_id: "c_rotated",
          handoff_summary: "must-not-be-carried",
          handoff_id: "handoff-rotated",
          summary_redactions: 0,
        };
      }
      return undefined;
    });
    useStore.setState({
      modelProfiles: [current],
      activeModelId: current.id,
      llm: { ...useStore.getState().llm, model: current.model },
      currentConversationId: "conv-catalog-gap",

    });

    await loadModelLibraryIntoStore({ preserveConversation: true });

    const st = useStore.getState();
    expect(st.activeModelId).toBe(current.id);
    expect(st.llm.model).toBe(current.model);
    expect(st.currentConversationId).toBe("conv-catalog-gap");
    expect(invokeMock).not.toHaveBeenCalledWith(
      "codex_runtime_prepare_switch",
      expect.anything(),
    );
  });

  it("迁移愈合遇凭据安全拒读,不回落内存 key", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "model_library_list") return [provider({ legacy_entry_id: "m_aaaa0001" })];
      if (cmd === "secret_get") throw "model_provider_credential_update_incomplete:p_aaaa0001";
      return undefined;
    });
    useStore.setState({ activeModelId: "m_aaaa0001" });
    useStore.getState().setLLMConfig({ apiKey: "cached-key" });
    await loadModelLibraryIntoStore();
    expect(useStore.getState().activeModelId).toBe("p_aaaa0001:deepseek-chat");
    expect(useStore.getState().llm.apiKey).toBe("");
  });

  it("activeModelId 查无对应(既非现有 profile 也无 legacy 映射)→ 保留缺失标记，不回退内置", async () => {
    invokeMock.mockImplementation(async (cmd) =>
      cmd === "model_library_list" ? [] : undefined,
    );
    useStore.setState({ activeModelId: "m_deadbeef" });
    await loadModelLibraryIntoStore();
    expect(useStore.getState().activeModelId).toBe("m_deadbeef");
    expect(useStore.getState().modelProfiles.some((p) => p.id === "m_deadbeef")).toBe(false);
  });

  // PR #203 终审特征测试(2026-11-23):复核员称「删除 active 行总会回内置」
  // 不成立 —— `loadModelLibraryIntoStore` 的 edited 分支(模型库 Task 11,
  // src/lib/modelProfiles.ts)在同一次保存/代际匹配时先找**同 provider**
  // 仍可用的第一个 Chat 投影,不存在才回内置;另一个 supplier 不能被选;
  // 保存未变的当前项不切换。不改回退策略,这里只钉死行为。
  it("保存删掉 active 模型但同家仍有可用行:active 落到同家另一行,不回内置、不选别家", async () => {
    const post = provider({
      id: "p_cccc0003",
      name: "SameVendor",
      models: [{ id: "kept" }, { id: "other" }],
    });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "model_library_list") return [post];
      if (cmd === "secret_get") return "sk-same";
      return undefined;
    });
    useStore.setState({ activeModelId: "p_cccc0003:dropped" });
    await loadModelLibraryIntoStore({
      edit: {
        ...captureModelActivation(),
        providerId: "p_cccc0003",
        activate: false,
        preserveCurrentKey: false,
      },
    });
    const st = useStore.getState();
    // 同 provider 的第一条可用 Chat 投影(kept 在 other 之前)
    expect(st.activeModelId).toBe("p_cccc0003:kept");
    expect(st.llm.apiKey).toBe("sk-same");
  });

  it("保存删掉 active 模型且同家再无可用行:等待重新选择", async () => {
    const post = provider({
      id: "p_cccc0003",
      name: "SameVendor",
      // 模型 protocols 不覆盖 chat 且 openai 切片缺失 → 无 Chat 投影
      models: [{ id: "left-only", protocols: ["responses"] }],
    });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "model_library_list") return [post];
      if (cmd === "secret_get") return "sk-same";
      return undefined;
    });
    useStore.setState({ activeModelId: "p_cccc0003:dropped" });
    await loadModelLibraryIntoStore({
      edit: {
        ...captureModelActivation(),
        providerId: "p_cccc0003",
        activate: false,
        preserveCurrentKey: false,
      },
    });
    expect(useStore.getState().activeModelId).toBe("p_cccc0003:dropped");
    expect(useStore.getState().modelProfiles.some((p) => p.id === "p_cccc0003:dropped")).toBe(false);
    expect(useStore.getState().llm.apiKey).toBe("");
  });

  it("保存未动当前 active 项:active 仍指原行(不回内置、不跳到别家别行)", async () => {
    const post = provider({
      id: "p_cccc0003",
      name: "SameVendor",
      models: [{ id: "kept" }, { id: "other" }],
    });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "model_library_list") return [post];
      if (cmd === "secret_get") return "sk-same";
      return undefined;
    });
    useStore.setState({ activeModelId: "p_cccc0003:kept" });
    await loadModelLibraryIntoStore({
      edit: {
        ...captureModelActivation(),
        providerId: "p_cccc0003",
        activate: false,
        preserveCurrentKey: true,
      },
    });
    const st = useStore.getState();
    // 不切换:active 仍是原行(不是 builtin,也不是同家的 other)
    expect(st.activeModelId).toBe("p_cccc0003:kept");
    expect(st.llm.apiKey).toBe("sk-same");
  });

  // C1 回归钉死(2026-10-17):persist 明文快照 key(rehydrate 带出的升级前
  // 残留 / 首启迁移写失败的内存保留)+ activeModelId 愈合 —— 愈合按新 p_
  // 键名现读 keychain 必空,若直接投 "" 会把 llm.apiKey 覆盖成空,boot 第
  // 三步 initSecretsFromKeychain 的明文迁移(`if (st.llm.apiKey)`)读到空
  // 值永不执行,key 随下一次 persist scrub 静默丢失。断言:愈合回落内存
  // 明文 key 不丢,且明文迁移仍把它写进愈合目标的 per-profile key。
  it("明文快照 key + activeModelId 愈合:key 不丢,initSecrets 明文迁移仍执行", async () => {
    const { keychain } = mockBackend({}, [
      provider({ legacy_entry_id: "m_aaaa0001" }),
    ]);
    // rehydrate 带出的升级前明文快照:active 还是旧 m_ id,llm.apiKey 是明文
    useStore.setState({ activeModelId: "m_aaaa0001" });
    useStore.getState().setLLMConfig({ apiKey: "sk-plain" });
    // boot 第二步:镜像加载 + 愈合(keychain 无新 p_ 键 → 回落内存明文)
    await loadModelLibraryIntoStore();
    expect(useStore.getState().activeModelId).toBe("p_aaaa0001:deepseek-chat");
    expect(useStore.getState().llm.apiKey).toBe("sk-plain");
    // boot 第三步:明文迁移写进愈合目标的 per-profile key,清空后回填等值
    await initSecretsFromKeychain();
    expect(keychain.get(llmApiKeyName("p_aaaa0001"))).toBe("sk-plain");
    expect(useStore.getState().llm.apiKey).toBe("sk-plain");
  });
});

describe("migrateChatProfilesToLibrary", () => {
  it("旧 byok profile 上推为 provider(id 置空由 Rust 铸造;legacy_entry_id 定格旧 id);key 显式随 upsert 携带", async () => {
    // v2:新 provider 的 keychain key 名是 llm_api_key_<新 p_id>,旧 m_ key
    // 不会自动跟随 —— 上推必须显式读出旧 key 随 apiKey 参数上交(Rust 在
    // 同一把锁里写到新键)。
    const { upserts } = mockBackend({
      [llmApiKeyName("m_bbbb0002")]: "sk-own",
    });
    useStore.setState({
      legacyChatProfiles: [byokB],
      modelLibrarySynced: false,
    });
    await migrateChatProfilesToLibrary();
    expect(upserts).toHaveLength(1);
    expect(upserts[0].provider.id).toBe("");
    expect(upserts[0].provider.name).toBe("OpenAI");
    expect(upserts[0].provider.legacy_entry_id).toBe("m_bbbb0002");
    expect(upserts[0].provider.chat).toEqual(profileToChatEndpoint(byokB));
    expect(upserts[0].provider.anthropic).toBeNull();
    expect(upserts[0].provider.openai).toBeNull();
    expect(upserts[0].provider.models).toEqual([
      { id: "gpt-4o-mini", vision: "auto", protocols: ["chat"] },
    ]);
    expect(upserts[0].apiKey).toBe("sk-own");
    // 上推路径不清 key(clearApiKey 缺省 false)
    expect(upserts[0].clearApiKey).toBe(false);
    expect(useStore.getState().modelLibrarySynced).toBe(true);
    // R11:成功后清空重试来源(下一次 persist 即从 localStorage 移除)
    expect(useStore.getState().legacyChatProfiles).toEqual([]);
  });

  it("内置条目不上推;空 name 回落 model 作显示名", async () => {
    const { upserts } = mockBackend();
    useStore.setState({
      legacyChatProfiles: [{ ...byokB, name: "" }],
      modelLibrarySynced: false,
    });
    await migrateChatProfilesToLibrary();
    expect(upserts).toHaveLength(1);
    expect(upserts[0].provider.name).toBe("gpt-4o-mini");
  });

  // 2026-10-22(review F4-6):上推路径把库镜像原样 upsert 回去 —— 镜像里
  // 每个模型行都带 Rust 算出的 `effective_thinking`。计算字段不得回写
  // (契约此前只由 Rust 单侧保证),写库漏斗统一剥掉;用户显式声明
  // `thinking` 必须保留。
  it("上推路径:计算字段 effective_thinking 不回传(thinking 显式声明保留)", async () => {
    const existing = provider({
      chat: null,
      legacy_entry_id: "m_aaaa0001",
      models: [
        { id: "deepseek-chat", thinking: false, effective_thinking: true },
      ],
    });
    const { upserts } = mockBackend({}, [existing]);
    useStore.setState({
      legacyChatProfiles: [byokA],
      modelLibrarySynced: false,
    });
    await migrateChatProfilesToLibrary();
    expect(upserts).toHaveLength(1);
    const row = upserts[0].provider.models[0]!;
    expect("effective_thinking" in row).toBe(false);
    expect(row.thinking).toBe(false);
  });

  it("旧 key 缺失且带 legacyKeyFallback:旧单 key 随 upsert 上收", async () => {
    const { upserts } = mockBackend({
      [SECRET_KEY_LLM_API_KEY]: "sk-legacy",
    });
    useStore.setState({
      legacyChatProfiles: [byokA],
      modelLibrarySynced: false,
    });
    await migrateChatProfilesToLibrary();
    expect(upserts).toHaveLength(1);
    expect(upserts[0].apiKey).toBe("sk-legacy");
  });

  it("旧 per-profile key 已存在:不回落旧单 key", async () => {
    const { upserts } = mockBackend({
      [llmApiKeyName("m_aaaa0001")]: "sk-own",
      [SECRET_KEY_LLM_API_KEY]: "sk-legacy",
    });
    useStore.setState({
      legacyChatProfiles: [byokA],
      modelLibrarySynced: false,
    });
    await migrateChatProfilesToLibrary();
    expect(upserts[0].apiKey).toBe("sk-own");
  });

  it("幂等:旗标已 true 时零 IPC", async () => {
    const { calls } = mockBackend();
    useStore.setState({
      legacyChatProfiles: [byokA],
      modelLibrarySynced: true,
    });
    await migrateChatProfilesToLibrary();
    expect(calls).toEqual([]);
  });

  it("上推失败:旗标保持 false、重试来源不丢(下次 boot 重试)", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "secret_get") return null;
      if (cmd === "model_library_upsert") throw new Error("disk full");
      return undefined;
    });
    useStore.setState({
      legacyChatProfiles: [byokB],
      modelLibrarySynced: false,
    });
    await migrateChatProfilesToLibrary();
    expect(useStore.getState().modelLibrarySynced).toBe(false);
    // R11:重试来源是独立字段,不会被镜像重读覆盖 —— 下次 boot 有素材重试
    expect(useStore.getState().legacyChatProfiles).toEqual([byokB]);
  });

  it("无 byok 条目(全默认用户):直接置旗标", async () => {
    const { upserts } = mockBackend();
    await migrateChatProfilesToLibrary();
    expect(upserts).toHaveLength(0);
    expect(useStore.getState().modelLibrarySynced).toBe(true);
  });

  // PR #203 终审修复(2026-11-23):迁移对每条旧 m_ 源持单飞票跨「读 key +
  // 写库」全程 —— 持票期间显式删除/保存拿不到票,不竞争;完成后票随
  // finally 释放,条目已消费。
  it("迁移持旧 m_ 源单飞票跨整条上推:持票期间删除拿不到票,完成后释放", async () => {
    let releaseUpsert!: (v: unknown) => void;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "secret_get") return "sk-own";
      if (cmd === "model_library_list") return [];
      if (cmd === "model_library_upsert") {
        return new Promise((resolve) => {
          releaseUpsert = resolve;
        });
      }
      return undefined;
    });
    useStore.setState({
      legacyChatProfiles: [byokB],
      modelLibrarySynced: false,
    });
    const migrating = migrateChatProfilesToLibrary();
    await vi.waitFor(() => {
      expect(
        invokeMock.mock.calls.some(([c]) => c === "model_library_upsert"),
      ).toBe(true);
    });
    // 持票期间:显式删除(或复制前移)拿不到同一旧源的票
    expect(acquireLegacyChatSource("m_bbbb0002")).toBeNull();
    releaseUpsert({ providers: [], warnings: [] });
    await migrating;
    // 迁移完成:条目消费、票释放
    expect(useStore.getState().legacyChatProfiles).toEqual([]);
    const lease = acquireLegacyChatSource("m_bbbb0002");
    expect(lease).not.toBeNull();
    releaseLegacyChatSource(lease);
  });

  // PR #203 终审修复(2026-11-23):删除先行(持票 → 摘条目 → 释放)后,boot
  // 迁移不得把已删旧源写回库 —— 删除接管后迁移对该源无事可做。
  it("显式删除先行摘除后,boot 迁移不复活已删旧源", async () => {
    const { upserts } = mockBackend({
      [llmApiKeyName("m_bbbb0002")]: "sk-own",
    });
    useStore.setState({
      legacyChatProfiles: [byokB],
      modelLibrarySynced: false,
    });
    // 显式删除已完成(本测试直接模拟其 store 效果:条目摘除)
    useStore.getState().setLegacyChatProfiles([]);
    await migrateChatProfilesToLibrary();
    expect(upserts).toHaveLength(0);
    // 无遗留 byok 来源 → 一次性旗标可置位
    expect(useStore.getState().modelLibrarySynced).toBe(true);
  });

  it("上推期间被删除的条目跳过,不写回库(R12 复审)", async () => {
    // 循环开始时快照的 legacy 里还有 B,但用户在 A 上推的窗口里从 Settings
    // 删掉了 B(删除路径会把 B 从 legacyChatProfiles 摘掉)。不复查的话旧
    // 快照会把 B 写回库:provider 复活、key 已经没了,那个模型一点就 401。
    const upserted: string[] = [];
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === "secret_get") return null;
      if (cmd === "model_library_list") return [];
      if (cmd === "model_library_upsert") {
        upserted.push(
          ((args ?? {}) as { provider: ModelProvider }).provider.legacy_entry_id ?? "",
        );
        // 第一条落点的同时:用户在 Settings 删掉了第二条
        useStore.getState().setLegacyChatProfiles([byokA]);
        return { providers: [], warnings: [] };
      }
      return undefined;
    });
    useStore.setState({
      legacyChatProfiles: [byokA, byokB],
      modelLibrarySynced: false,
    });
    await migrateChatProfilesToLibrary();
    expect(upserted).toEqual(["m_aaaa0001"]);
    expect(useStore.getState().modelLibrarySynced).toBe(true);
    expect(useStore.getState().legacyChatProfiles).toEqual([]);
  });

  it("库里已有同 legacy_entry_id 的 provider:按现有切片合并,不回退用户后来的编辑(R12)", async () => {
    // 上推失败一次后旗标停在 false,此后每次 boot 都重试;而
    // legacyChatProfiles 是升级当时的快照、永不更新。用户可能已经改过端点、
    // 甚至在 Agents 面板给这条配了 anthropic/openai —— 重试必须「补齐旧
    // 数据」,而不是拿旧快照整条覆盖(会把刚配好的端点抹掉)。
    const existing = provider({
      id: "p_aaaa0001",
      name: "用户改过的名字",
      legacy_entry_id: "m_aaaa0001",
      chat: {
        base_url: "https://relay.example.com/v1",
        reasoning_model: null,
        thinking: "off",
        max_context_messages: 12,
      },
      anthropic: { base_url: "https://api.kimi.com/coding" },
      openai: { base_url: "https://api.kimi.com/coding/v1" },
      models: [{ id: "deepseek-chat", vision: "on" as const }],
    });
    const { upserts } = mockBackend(
      { [SECRET_KEY_LLM_API_KEY]: "sk-legacy" },
      [existing],
    );
    useStore.setState({
      legacyChatProfiles: [byokA],
      modelLibrarySynced: false,
    });
    await migrateChatProfilesToLibrary();
    expect(upserts).toHaveLength(0);
    expect(useStore.getState().legacyChatProfiles).toEqual([]);
  });

  it("库外条目:vision 取旧 profile 上的声明(缺省 auto)", async () => {
    const { upserts } = mockBackend();
    useStore.setState({
      legacyChatProfiles: [{ ...byokB, vision: "off" }],
      modelLibrarySynced: false,
    });
    await migrateChatProfilesToLibrary();
    expect(upserts).toHaveLength(1);
    expect(upserts[0].provider.models[0].vision).toBe("off");
  });
});

describe("wireOf(端点能力声明的读取口径)", () => {
  it("缺省 / 未知值按 chat;responses / both 原样", () => {
    expect(wireOf({})).toBe("chat");
    expect(wireOf({ wire: "weird" })).toBe("chat");
    expect(wireOf({ wire: "responses" })).toBe("responses");
    expect(wireOf({ wire: "both" })).toBe("both");
    // Rust `gateway_protocol_slice` 的 wire 读取先 trim 再匹配(upsert 会
    // normalize,但手工编辑的库文件可能带空白),TS 侧必须同口径,否则 UI
    // 禁用而 Rust 接受绑定。
    expect(wireOf({ wire: " responses " })).toBe("responses");
    expect(wireOf(null)).toBe("chat");
  });
});

describe("gatewayOpenAiSlices 的非 canonical IPC 防御", () => {
  it("目录契约未加载时 ChatGPT 仍只认原生 Responses,不退回普通 Chat 适配", () => {
    __resetProviderCatalogCacheForTests();
    const chatgpt = provider({
      preset_id: "openai-chatgpt",
      chat: {
        base_url: "https://chat.example/v1",
        reasoning_model: null,
        thinking: "auto",
        max_context_messages: null,
      },
      openai: { base_url: "https://responses.example/v1", wire: "chat" },
      models: [{ id: "gpt-test", responses_via_chat: true }],
    });
    expect(gatewayOpenAiSlices(chatgpt, chatgpt.models[0]!)).toEqual({
      chatBaseUrl: "https://responses.example/v1",
      responsesBaseUrl: null,
      responsesViaChat: false,
    });
  });
});

// 2026-10-03 设计修订;2026-10-16 v2:三态声明下沉到模型级。
describe("vision 三态声明投影(模型级)", () => {
  it("visionOf:缺省 / 未知值按 auto;on / off 原样;trim 后匹配", () => {
    expect(visionOf(null)).toBe("auto");
    expect(visionOf({})).toBe("auto");
    expect(visionOf({ vision: "weird" })).toBe("auto");
    expect(visionOf({ vision: "on" })).toBe("on");
    expect(visionOf({ vision: "off" })).toBe("off");
    expect(visionOf({ vision: " off " })).toBe("off");
  });

  it("providerModelToProfile:vision 取自模型级声明;缺省 auto", () => {
    const pv = provider();
    expect(providerModelToProfile(pv, pv.models[0])!.vision).toBe("auto");
    expect(providerModelToProfile(pv, { id: "m1", vision: "on" })!.vision).toBe("on");
    expect(providerModelToProfile(pv, { id: "m1", vision: "off" })!.vision).toBe("off");
  });

  it("providerModelToProfile:chat 缺失回退 openai 时 vision 不受影响(模型级字段)", () => {
    const pv = provider({
      chat: null,
      openai: { base_url: "https://api.openai.com/v1" },
    });
    expect(providerModelToProfile(pv, { id: "m1", vision: "off" })!.vision).toBe("off");
  });
});

// 2026-10-20 批次一 Task 1:ModelProvider.extra_headers / ProviderModel.capabilities
// 数据模型 —— Rust 镜像 wire 形状(serde_json 往返)与序列化保持。
describe("modelLibrary extra_headers / capabilities 镜像", () => {
  it("字段在 wire 形状上往返(snake_case)", () => {
    const p: ModelProvider = {
      id: "p_0123abcd",
      name: "P",
      chat: null,
      anthropic: null,
      openai: null,
      models: [{ id: "m1", capabilities: ["tool_use", "thinking"] }],
      extra_headers: { "x-opencode-session": "$KAYA_SESSION_FINGERPRINT" },
    };
    const round = JSON.parse(JSON.stringify(p)) as ModelProvider;
    expect(round.extra_headers?.["x-opencode-session"]).toBe(
      "$KAYA_SESSION_FINGERPRINT",
    );
    expect(round.models[0].capabilities).toEqual(["tool_use", "thinking"]);
  });

  it("ProviderModel.capabilities 可独立赋值", () => {
    const m: ProviderModel = {
      id: "m1",
      capabilities: ["thinking", "image_in"],
    };
    const round = JSON.parse(JSON.stringify(m)) as ProviderModel;
    expect(round.capabilities).toEqual(["thinking", "image_in"]);
  });
});

// 2026-10-21 上下文窗口修复:人类可读形态(只读显示)与编辑解析。
describe("上下文窗口格式化 / 解析", () => {
  it("格式化(只读徽标):2 幂系按 1024 进制,十进制兜底,都不整除按原值", () => {
    // 2 幂系(1024 进制)。
    expect(formatContextWindow(1048576)).toBe("1M");
    expect(formatContextWindow(2097152)).toBe("2M");
    expect(formatContextWindow(262144)).toBe("256K");
    expect(formatContextWindow(131072)).toBe("128K");
    // 十进制(128000 / 200000 / 1000000 —— 128000 虽能被 1024 整除,
    // 但商 125 不是 2 的幂,按十进制显示成 128K)。
    expect(formatContextWindow(128000)).toBe("128K");
    expect(formatContextWindow(200000)).toBe("200K");
    expect(formatContextWindow(1000000)).toBe("1M");
    // 不整除 → 原值。
    expect(formatContextWindow(1234567)).toBe("1234567");
    expect(formatContextWindow(0)).toBe("");
    expect(formatContextWindow(null)).toBe("");
    expect(formatContextWindow(undefined)).toBe("");
  });

  it("解析:纯 token 数 / K / M(1024 进制,大小写不敏感)", () => {
    expect(parseContextWindowTokens("1048576")).toBe(1048576);
    expect(parseContextWindowTokens("1M")).toBe(1048576);
    expect(parseContextWindowTokens("1m")).toBe(1048576);
    expect(parseContextWindowTokens("256K")).toBe(262144);
    expect(parseContextWindowTokens(" 256k ")).toBe(262144);
    expect(parseContextWindowTokens("1.5M")).toBe(1572864);
  });

  it("解析:空串 / 非法值 / < 1024 → null(review I3:裸小数字不得静默成 tokens)", () => {
    expect(parseContextWindowTokens("")).toBe(null);
    expect(parseContextWindowTokens("   ")).toBe(null);
    expect(parseContextWindowTokens("abc")).toBe(null);
    expect(parseContextWindowTokens("-1")).toBe(null);
    expect(parseContextWindowTokens("0")).toBe(null);
    // 防呆下限:< 1K 一律拒绝(用户敲 "256" 心里想 256K,不得落成 256 tokens)。
    expect(parseContextWindowTokens("256")).toBe(null);
    expect(parseContextWindowTokens("1")).toBe(null);
    expect(parseContextWindowTokens("1023")).toBe(null);
    expect(parseContextWindowTokens("1024")).toBe(1024);
  });
});
