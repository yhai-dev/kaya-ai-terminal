// 2026-08-10 安全审查 Task 4:API key 持久化 localStorage → OS keychain。
//
// 覆盖 src/lib/secrets.ts 的 initSecretsFromKeychain():
//   - 一次性迁移:内存(rehydrate 旧 payload)里的明文 apiKey 写进
//     keychain,清内存,persist 重写 scrub localStorage;
//   - 幂等:迁移完成后第二次 init 不再写 keychain;
//   - 回填:正常启动(partialize 已 scrub)从 keychain 读回内存;
//   - keychain 写失败时保留内存态(仅本次会话可用;localStorage 已被
//     version bump scrub,无"下次启动重试",quit 后需在 Settings 重填);
//   - 迁移写失败的 key 跳过回填(读写 ACL 不对称边角:读回的旧值不能
//     覆盖内存中较新的迁移值,Round 2 review)。
// keychain 用 invokeMock 内的 Map 模拟(Rust secret_* 命令的 IPC 形状:
// invoke("secret_get" | "secret_set" | "secret_delete", { key, value? }))。

import { describe, it, expect, beforeEach } from "vitest";
import {
  useStore,
  flushPersistedState,
  defaultSearchProviders,
  builtinModelProfile,
  type ModelProfile,
} from "../store";
import {
  initSecretsFromKeychain,
  llmApiKeyName,
  SECRET_KEY_LLM_API_KEY,
  SECRET_KEY_SEARCH_API_KEY_TAVILY,
  acquireLegacyChatSource,
  releaseLegacyChatSource,
  __resetKeychainUnavailableWarnForTests,
} from "../secrets";
import { subscribeToasts, clearAllToasts, type Toast } from "../toast";
import { invokeMock } from "../../test/setup";

/**
 * v39(2026-08-29 模型一级公民):llm key 归属 active byok profile 的
 * per-profile keychain key(`llm_api_key_<profileId>`)。本文件的既有
 * 用例统一在 active byok 态下跑,旧单 key `llm_api_key` 的断言由
 * 「复制前移」用例(文件尾部 describe)承接。
 * R2 评审修复(2026-08-29):BYOK_PROFILE 带 legacyKeyFallback 标记
 * (模拟 v39 迁移派生条目)—— 既有用例的 legacy 回落断言依赖它;
 * 无标记(新建条目)的行为由专门的 R2 用例覆盖。
 */
const BYOK_PROFILE: ModelProfile = {
  id: "m_aaaa0001",
  kind: "byok",
  name: "",
  baseUrl: "https://api.deepseek.com/v1",
  model: "deepseek-chat",
  reasoningModel: "deepseek-chat",
  thinking: false,
  maxContextMessages: 50,
  legacyKeyFallback: true,
};

/** 用 Map 模拟 keychain;返回底层 Map 供断言。 */
function mockKeychain(initial: Record<string, string> = {}) {
  const keychain = new Map<string, string>(Object.entries(initial));
  invokeMock.mockImplementation(async (cmd, args) => {
    const a = (args ?? {}) as { key?: string; value?: string };
    if (cmd === "secret_get") return keychain.get(a.key!) ?? null;
    if (cmd === "secret_set") {
      keychain.set(a.key!, a.value!);
      return undefined;
    }
    if (cmd === "secret_delete") {
      keychain.delete(a.key!);
      return undefined;
    }
    return undefined;
  });
  return keychain;
}

function readPersisted(): {
  state: { llm: { apiKey: string }; searchProviders: { apiKey: string }[] };
} {
  return JSON.parse(localStorage.getItem("kaya")!);
}

beforeEach(() => {
  localStorage.clear();
  useStore.setState({
    llm: { ...useStore.getInitialState().llm, apiKey: "" },
    searchProviders: defaultSearchProviders,
    // v39:active byok profile —— llm key 的迁移/回填都走 per-profile key
    modelProfiles: [builtinModelProfile(), BYOK_PROFILE],
    activeModelId: BYOK_PROFILE.id,
    // PR #203:旧 m_ 槽的复制前移要求旧源仍在(legacyChatProfiles 未摘)
    legacyChatProfiles: [],
  });
});

describe("initSecretsFromKeychain — 一次性迁移(rehydrate 后内存有旧明文)", () => {
  it("旧 llm.apiKey + tavily key 迁进 keychain,内存回填,localStorage scrub", async () => {
    const keychain = mockKeychain();
    // 模拟 v29 rehydrate 后的内存态:旧 persisted JSON 的明文 apiKey 还在
    useStore.setState({
      llm: { ...useStore.getState().llm, apiKey: "sk-legacy" },
      searchProviders: [
        {
          provider: "tavily",
          apiKey: "tvly-legacy",
          searchEnabled: true,
          extractEnabled: false,
        },
      ],
    });

    await initSecretsFromKeychain();

    // 1) keychain 收到两个键(v39:llm 写 active byok 的 per-profile key)
    expect(keychain.get(llmApiKeyName(BYOK_PROFILE.id))).toBe("sk-legacy");
    expect(keychain.get(SECRET_KEY_SEARCH_API_KEY_TAVILY)).toBe("tvly-legacy");
    // 2) 内存态:keychain 值回填(LLM/搜索调用仍从内存拿 key,行为不变)
    expect(useStore.getState().llm.apiKey).toBe("sk-legacy");
    expect(useStore.getState().searchProviders[0]?.apiKey).toBe("tvly-legacy");
    // 开关等非 secret 字段不受影响
    expect(useStore.getState().searchProviders[0]?.searchEnabled).toBe(true);
    // 3) persist 重写后 localStorage 已 scrub
    flushPersistedState();
    const persisted = readPersisted();
    expect(persisted.state.llm.apiKey).toBe("");
    expect(persisted.state.searchProviders[0]?.apiKey).toBe("");
  });

  it("幂等:迁移完成后第二次 init 不再写 keychain", async () => {
    const keychain = mockKeychain();
    useStore.setState({
      llm: { ...useStore.getState().llm, apiKey: "sk-legacy" },
      searchProviders: [
        {
          provider: "tavily",
          apiKey: "tvly-legacy",
          searchEnabled: true,
          extractEnabled: false,
        },
      ],
    });
    await initSecretsFromKeychain();

    // 模拟下一次启动:partialize 已 scrub,rehydrate 出的内存 apiKey 为 ""
    useStore.setState({
      llm: { ...useStore.getState().llm, apiKey: "" },
      searchProviders: useStore
        .getState()
        .searchProviders.map((p) => ({ ...p, apiKey: "" })),
    });
    invokeMock.mockClear();

    await initSecretsFromKeychain();

    const setCalls = invokeMock.mock.calls.filter(([cmd]) => cmd === "secret_set");
    expect(setCalls).toHaveLength(0);
    // 回填仍发生:keychain 值进内存
    expect(useStore.getState().llm.apiKey).toBe("sk-legacy");
    expect(keychain.get(llmApiKeyName(BYOK_PROFILE.id))).toBe("sk-legacy");
  });

  it("keychain 写失败时保留内存态(不清残留,仅本次会话可用;quit 后需重填)", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "secret_set") throw new Error("keychain locked");
      if (cmd === "secret_get") return null;
      return undefined;
    });
    useStore.setState({
      llm: { ...useStore.getState().llm, apiKey: "sk-legacy" },
      searchProviders: [
        {
          provider: "tavily",
          apiKey: "tvly-legacy",
          searchEnabled: true,
          extractEnabled: false,
        },
      ],
    });

    // 不抛错(失败静默降级,不阻塞 boot)
    await expect(initSecretsFromKeychain()).resolves.toBeUndefined();
    // 内存残留保留 —— 用户本次会话仍可用
    expect(useStore.getState().llm.apiKey).toBe("sk-legacy");
    expect(useStore.getState().searchProviders[0]?.apiKey).toBe("tvly-legacy");
  });

  it("迁移写失败的 key 跳过回填:内存新值不被 keychain 旧值覆盖(Round 2 review)", async () => {
    // 读写 ACL 不对称的边角:secret_set 被拒,secret_get 放行 ——
    // 读回的是 keychain 里的旧值,回填不能用旧值覆盖内存里较新的迁移值。
    const keychain = new Map<string, string>([
      [SECRET_KEY_LLM_API_KEY, "sk-old-in-keychain"],
      [SECRET_KEY_SEARCH_API_KEY_TAVILY, "tvly-old-in-keychain"],
    ]);
    invokeMock.mockImplementation(async (cmd, args) => {
      const a = (args ?? {}) as { key?: string; value?: string };
      if (cmd === "secret_set") {
        // llm 写被拒(ACL,v39 起迁移目标是 active byok 的 per-profile
        // key);tavily 写正常 —— 同时覆盖两条路径
        if (a.key === llmApiKeyName(BYOK_PROFILE.id))
          throw new Error("ACL write denied");
        keychain.set(a.key!, a.value!);
        return undefined;
      }
      if (cmd === "secret_get") return keychain.get(a.key!) ?? null;
      return undefined;
    });
    useStore.setState({
      llm: { ...useStore.getState().llm, apiKey: "sk-new" },
      searchProviders: [
        {
          provider: "tavily",
          apiKey: "tvly-new",
          searchEnabled: true,
          extractEnabled: false,
        },
      ],
    });

    await initSecretsFromKeychain();

    // llm:迁移写失败 → 内存残留不清、回填跳过,较新的值不被旧值覆盖
    expect(useStore.getState().llm.apiKey).toBe("sk-new");
    expect(keychain.get(SECRET_KEY_LLM_API_KEY)).toBe("sk-old-in-keychain");
    // tavily:迁移成功的 key 照常回填(经 keychain 往返,值不变、语义不变)
    expect(useStore.getState().searchProviders[0]?.apiKey).toBe("tvly-new");
    expect(keychain.get(SECRET_KEY_SEARCH_API_KEY_TAVILY)).toBe("tvly-new");
  });
});

describe("initSecretsFromKeychain — 正常启动回填(内存无残留)", () => {
  it("凭据安全拒读时清空内存,禁止 legacy 或迁移写失败保留值回落", async () => {
    for (const reason of ["credential_update_incomplete", "configuration_changed", "endpoint_unconfirmed"]) {
      const profile = { ...BYOK_PROFILE, id: "p_aaaa0001:deepseek-chat" };
      useStore.setState({ modelProfiles: [builtinModelProfile(), profile], activeModelId: profile.id });
      useStore.getState().setLLMConfig({ apiKey: "cached-key" });
      invokeMock.mockImplementation(async (cmd, args) => {
        const a = args as { key: string };
        if (cmd === "secret_set") throw new Error("migration write failed");
        if (cmd === "secret_get" && a.key === llmApiKeyName("p_aaaa0001")) {
          throw new Error(`model_provider_${reason}:p_aaaa0001`);
        }
        return cmd === "secret_get" && a.key === SECRET_KEY_LLM_API_KEY ? "legacy-key" : null;
      });
      await initSecretsFromKeychain();
      expect(useStore.getState().llm.apiKey).toBe("");
    }
  });

  it("keychain 有值 → 填入内存 llm.apiKey 与既有 tavily 条目", async () => {
    mockKeychain({
      [SECRET_KEY_LLM_API_KEY]: "sk-from-keychain",
      [SECRET_KEY_SEARCH_API_KEY_TAVILY]: "tvly-from-keychain",
    });
    // scrub 后的内存态:apiKey 为 "",条目与开关保留
    useStore.setState({
      searchProviders: [
        {
          provider: "tavily",
          apiKey: "",
          searchEnabled: true,
          extractEnabled: true,
        },
      ],
    });

    await initSecretsFromKeychain();

    expect(useStore.getState().llm.apiKey).toBe("sk-from-keychain");
    expect(useStore.getState().searchProviders[0]).toEqual({
      provider: "tavily",
      apiKey: "tvly-from-keychain",
      searchEnabled: true,
      extractEnabled: true,
    });
  });

  it("keychain 有 tavily key 但内存无条目 → 补默认关闭开关的条目", async () => {
    mockKeychain({
      [SECRET_KEY_SEARCH_API_KEY_TAVILY]: "tvly-orphan",
    });
    useStore.setState({ searchProviders: [] });

    await initSecretsFromKeychain();

    expect(useStore.getState().searchProviders).toEqual([
      {
        provider: "tavily",
        apiKey: "tvly-orphan",
        searchEnabled: false,
        extractEnabled: false,
      },
    ]);
  });

  it("keychain 为空 → 内存保持空,不写 store", async () => {
    mockKeychain();
    await initSecretsFromKeychain();
    expect(useStore.getState().llm.apiKey).toBe("");
    expect(useStore.getState().searchProviders).toEqual([]);
  });

  it("keychain 读取失败 → 静默跳过回填,不抛异常(2026-08-16 coverage)", async () => {
    // secretGet 抛错(IPC 失败 / keychain ACL 弹窗拒绝):走 catch 分支,
    // console.error 后 return —— 内存保持原样,不能把启动流程炸掉。
    invokeMock.mockImplementationOnce(async () => {
      throw new Error("keychain read denied");
    });
    useStore.setState({
      llm: { ...useStore.getState().llm, apiKey: "" },
    });
    await expect(initSecretsFromKeychain()).resolves.toBeUndefined();
    expect(useStore.getState().llm.apiKey).toBe("");
  });
});

describe("initSecretsFromKeychain — keychain 失败的 UI 信号(2026-08-31 W4)", () => {
  // keychain 读写失败此前只 console.error,BYOK 用户表现为 LLM 401 无从
  // 排查 —— session 内首次失败弹一次 toast.warning(防抖),文案指引
  // 「仅本次会话有效」。
  beforeEach(() => {
    clearAllToasts();
    __resetKeychainUnavailableWarnForTests();
  });

  function collectToasts(): { toasts: () => Toast[]; unsub: () => void } {
    let current: Toast[] = [];
    const unsub = subscribeToasts((ts) => {
      current = ts;
    });
    return { toasts: () => current, unsub };
  }

  it("迁移写失败 → 弹一次 session 级 warning toast(指引重填)", async () => {
    const c = collectToasts();
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "secret_set") throw new Error("keychain locked");
      if (cmd === "secret_get") return null;
      return undefined;
    });
    useStore.setState({
      llm: { ...useStore.getState().llm, apiKey: "sk-legacy" },
    });

    await initSecretsFromKeychain();

    const warnings = c.toasts().filter((t) => t.kind === "warning");
    expect(warnings).toHaveLength(1);
    expect(warnings[0]?.text).toBe(
      "系统钥匙串不可用 — API Key 等密钥仅本次会话有效,重启后需在设置中重新填写",
    );
  });

  it("防抖:同 session 多次失败(写 + 读)只弹一次 toast", async () => {
    const c = collectToasts();
    // 写与读都失败 —— 触发迁移写失败 + 回填读失败两个 catch 分支
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "secret_set" || cmd === "secret_get")
        throw new Error("keychain locked");
      return undefined;
    });
    useStore.setState({
      llm: { ...useStore.getState().llm, apiKey: "sk-legacy" },
      searchProviders: [
        {
          provider: "tavily",
          apiKey: "tvly-legacy",
          searchEnabled: true,
          extractEnabled: false,
        },
      ],
    });

    await initSecretsFromKeychain();
    // 第二次 init(模拟同 session 内再次触发)也不再加弹
    await initSecretsFromKeychain();

    const warnings = c
      .toasts()
      .filter((t) => t.kind === "warning" && t.text.includes("钥匙串不可用"));
    expect(warnings).toHaveLength(1);
  });

  it("keychain 正常 → 无 warning toast(不打扰)", async () => {
    const c = collectToasts();
    mockKeychain({ [llmApiKeyName(BYOK_PROFILE.id)]: "sk-ok" });
    await initSecretsFromKeychain();
    expect(c.toasts().filter((t) => t.kind === "warning")).toHaveLength(0);
  });
});

describe("store partialize(v30)— apiKey 不落 localStorage", () => {
  it("llm.apiKey 持久化时被 scrub 为 \"\",内存态保留", () => {
    useStore.getState().setLLMConfig({ apiKey: "sk-should-not-persist" });
    flushPersistedState();
    const persisted = readPersisted();
    expect(persisted.state.llm.apiKey).toBe("");
    // 内存态不变 —— LLM 调用(src/lib/llm.ts)仍从内存拿 key
    expect(useStore.getState().llm.apiKey).toBe("sk-should-not-persist");
  });
});

describe("initSecretsFromKeychain — v39 per-profile key", () => {
  it("active byok profile:从 llm_api_key_<id> 回填;缺失时从旧 llm_api_key 复制前移", async () => {
    const keychain = mockKeychain({ llm_api_key: "sk-legacy" });
    // PR #203:复制前移写旧 m_ 槽要求旧源仍在(未上推条目在重试来源里)
    useStore.setState({ legacyChatProfiles: [BYOK_PROFILE] });
    useStore.setState({
      modelProfiles: [
        builtinModelProfile(),
        {
          id: "m_aaaa0001", kind: "byok", name: "",
          baseUrl: "https://api.deepseek.com/v1", model: "deepseek-chat",
          reasoningModel: "deepseek-chat", thinking: false, maxContextMessages: 50,
          // R2 评审修复(2026-08-29):legacy 回落只服务迁移派生的 profile
          legacyKeyFallback: true,
        },
      ],
      activeModelId: "m_aaaa0001",
      llm: { ...useStore.getState().llm, provider: "openai-compatible", apiKey: "" },
    });
    await initSecretsFromKeychain();
    // 复制前移:新 key 有值,旧 key 保留(回滚兜底,下版本退役)
    expect(keychain.get("llm_api_key_m_aaaa0001")).toBe("sk-legacy");
    expect(keychain.get("llm_api_key")).toBe("sk-legacy");
    expect(useStore.getState().llm.apiKey).toBe("sk-legacy");
  });

  // PR #203 终审修复(2026-11-23):initSecrets 的复制前移与显式删除互斥 ——
  // 旧源已摘(删除完成)时跳过同槽写,迟到的 boot 回包不得复写已删专属 key;
  // 内存回填照旧(与本槽写无关)。
  it("旧源已摘:boot 复制前移跳过,不复写已删专属 key", async () => {
    const keychain = mockKeychain({ llm_api_key: "sk-legacy" });
    // legacyChatProfiles 为空 = 显式删除已摘除;active profile 仍在内存镜像
    await initSecretsFromKeychain();
    expect(keychain.get("llm_api_key_m_aaaa0001")).toBeUndefined();
    expect(keychain.get("llm_api_key")).toBe("sk-legacy");
    expect(useStore.getState().llm.apiKey).toBe("sk-legacy");
  });

  // PR #203 终审修复(2026-11-23):删除/迁移/保存持票期间,复制前移拿不到
  // 同一旧 m_ 源的票 → 本次跳过(best-effort,下次启动重试),不竞争删除。
  it("旧源持票在途(删除/迁移进行中):复制前移跳过,释放后下次启动重试", async () => {
    const keychain = mockKeychain({ llm_api_key: "sk-legacy" });
    useStore.setState({ legacyChatProfiles: [BYOK_PROFILE] });
    const lease = acquireLegacyChatSource("m_aaaa0001");
    expect(lease).not.toBeNull();
    try {
      await initSecretsFromKeychain();
      expect(keychain.get("llm_api_key_m_aaaa0001")).toBeUndefined();
      expect(keychain.get("llm_api_key")).toBe("sk-legacy");
    } finally {
      releaseLegacyChatSource(lease);
    }
    // 释放后:下一次 boot 的复制前移照常(先清内存 key,走复制前移而非明文迁移)
    useStore.getState().setLLMConfig({ apiKey: "" });
    const keychain2 = mockKeychain({ llm_api_key: "sk-legacy" });
    await initSecretsFromKeychain();
    expect(keychain2.get("llm_api_key_m_aaaa0001")).toBe("sk-legacy");
  });

  // R2 评审修复(2026-08-29):active byok 未带 legacyKeyFallback(新建
  // 条目)时,boot 不做 legacy 回落 —— 旧单 key 存在也不回填、不复制前移。
  it("无 legacyKeyFallback 标记的 active byok + legacy 存在:不回填不复制前移", async () => {
    const keychain = mockKeychain({ llm_api_key: "sk-legacy" });
    // 覆盖 beforeEach 的标记 profile:同一 profile 去掉 legacyKeyFallback
    const { legacyKeyFallback: _dropped, ...unflagged } = BYOK_PROFILE;
    useStore.setState({
      modelProfiles: [builtinModelProfile(), unflagged],
      activeModelId: BYOK_PROFILE.id,
      llm: { ...useStore.getState().llm, provider: "openai-compatible", apiKey: "" },
    });
    await initSecretsFromKeychain();
    expect(useStore.getState().llm.apiKey).toBe("");
    expect(keychain.get("llm_api_key_m_aaaa0001")).toBeUndefined();
    expect(keychain.get("llm_api_key")).toBe("sk-legacy");
  });

  it("per-profile key 已有权威值:不读旧 key 覆盖", async () => {
    const keychain = mockKeychain({
      llm_api_key: "sk-legacy",
      llm_api_key_m_aaaa0001: "sk-new",
    });
    useStore.setState({
      modelProfiles: [
        builtinModelProfile(),
        {
          id: "m_aaaa0001", kind: "byok", name: "",
          baseUrl: "https://api.deepseek.com/v1", model: "deepseek-chat",
          reasoningModel: "deepseek-chat", thinking: false, maxContextMessages: 50,
        },
      ],
      activeModelId: "m_aaaa0001",
      llm: { ...useStore.getState().llm, provider: "openai-compatible", apiKey: "" },
    });
    await initSecretsFromKeychain();
    expect(useStore.getState().llm.apiKey).toBe("sk-new");
    expect(keychain.get("llm_api_key_m_aaaa0001")).toBe("sk-new");
  });

  it("active 是 builtin:不回填任何 llm key", async () => {
    mockKeychain({ llm_api_key: "sk-legacy" });
    useStore.setState({
      modelProfiles: [builtinModelProfile()],
      activeModelId: "builtin",
      llm: { ...useStore.getState().llm, provider: "yunhou", apiKey: "" },
    });
    await initSecretsFromKeychain();
    expect(useStore.getState().llm.apiKey).toBe("");
  });

  // R1 评审修复(2026-08-29):boot 回填代际检查。secret_get 的 await
  // 窗口内用户可能已切走 active 模型(顶栏切换),把读到的旧 profile key
  // 写进 llm 快照会污染新 active 的配置 —— 写前必须复查 activeModelId。
  it("回填 await 窗口内 active 切到 builtin:llm.apiKey 不落(代际检查)", async () => {
    // llm 的两次 secret_get(per-profile + legacy)挂起,tavily 正常返回
    const pending: { key: string; res: (v: string | null) => void }[] = [];
    const keychain = new Map<string, string>([
      [SECRET_KEY_LLM_API_KEY, "sk-legacy"],
    ]);
    invokeMock.mockImplementation(async (cmd, args) => {
      const a = (args ?? {}) as { key?: string; value?: string };
      if (cmd === "secret_get") {
        if (a.key === SECRET_KEY_SEARCH_API_KEY_TAVILY) return null;
        return new Promise<string | null>((res) =>
          pending.push({ key: a.key!, res }),
        );
      }
      if (cmd === "secret_set") {
        keychain.set(a.key!, a.value!);
        return undefined;
      }
      return undefined;
    });
    // beforeEach 已 seed active byok(m_aaaa0001),内存 llm.apiKey ""
    const initPromise = initSecretsFromKeychain();
    // await 窗口内把 active 切到 builtin(模拟 switchActiveModel 投影)
    useStore.getState().setActiveModel("builtin", "");
    // 放行在途的 llm 读取
    for (const p of pending.splice(0)) p.res(keychain.get(p.key) ?? null);
    await initPromise;
    // active 已切走:旧 profile 的 key 不得写进 llm 快照
    expect(useStore.getState().activeModelId).toBe("builtin");
    expect(useStore.getState().llm.apiKey).toBe("");
  });
});
