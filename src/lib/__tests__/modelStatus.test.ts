import { __setProviderCatalogCacheForTests, __resetProviderCatalogCacheForTests } from "../providerCatalog";
import { beforeEach, describe, expect, it } from "vitest";
import {
  boundAgentIds,
  builtinAvailability,
  hasUsableApiKeyCredential,
  hasUsableChatCredential,
  providerAvailability,
} from "../modelStatus";
import type { ModelProvider } from "../modelLibrary";
import type { ProviderOAuthStatus } from "../providerOauth";
import { useStore } from "../store";

const provider = (over: Partial<ModelProvider>): ModelProvider => ({
  id: "p_00000001",
  name: "t",
  chat: null,
  anthropic: null,
  openai: null,
  models: [{ id: "deepseek-chat" }],
  ...over,
});
// v2 端点不再带 model;enabled 缺省 = 启用。
const ep = (enabled?: boolean) => ({
  base_url: "https://api.deepseek.com",
  enabled,
});

describe("providerAvailability(BYOK)", () => {
  it("key 存在 + 至少一个端点启用 → ok", () => {
    expect(providerAvailability(provider({ chat: { ...ep(), reasoning_model: null, thinking: "off", max_context_messages: null } }), true))
      .toEqual({ tone: "ok", reasonKey: "ok" });
  });
  it("key 缺失 → off/no_key(即使端点启用)", () => {
    expect(providerAvailability(provider({ chat: { ...ep(), reasoning_model: null, thinking: "off", max_context_messages: null } }), false))
      .toEqual({ tone: "off", reasonKey: "no_key" });
    expect(providerAvailability(provider({ chat: { ...ep(), reasoning_model: null, thinking: "off", max_context_messages: null } }), null))
      .toEqual({ tone: "off", reasonKey: "no_key" });
  });
  it("全部端点停用 → off/all_endpoints_disabled(key 存在也判不可用)", () => {
    expect(
      providerAvailability(
        provider({
          chat: { ...ep(false), reasoning_model: null, thinking: "off", max_context_messages: null },
          openai: ep(false),
        }),
        true,
      ),
    ).toEqual({ tone: "off", reasonKey: "all_endpoints_disabled" });
  });
});

// 2026-10-17(Phase 3 Task 4):auth_kind === "oauth" 的条目状态点由
// OAuth 状态(第三参)驱动,不再看 keychain api key 存在性。
describe("providerAvailability(oauth)", () => {
  const oauthStatus = (
    state: ProviderOAuthStatus["state"],
  ): ProviderOAuthStatus => ({
    provider_id: "p_00000001",
    state,
    user_code: null,
    verification_url: null,
    error: null,
  });
  const chatSlice = {
    ...ep(),
    reasoning_model: null,
    thinking: "off" as const,
    max_context_messages: null,
  };

  it("auth_kind=oauth:authorized → ok(api key 不存在也绿)", () => {
    expect(
      providerAvailability(provider({ chat: chatSlice, auth_kind: "oauth" }), false, oauthStatus("authorized")),
    ).toEqual({ tone: "ok", reasonKey: "ok" });
  });
  it("auth_kind=oauth:expired → off/oauth_expired", () => {
    expect(
      providerAvailability(provider({ chat: chatSlice, auth_kind: "oauth" }), false, oauthStatus("expired")),
    ).toEqual({ tone: "off", reasonKey: "oauth_expired" });
  });
  it("auth_kind=oauth:pending / idle / denied / error(含状态未知)→ off/not_logged_in", () => {
    for (const state of ["pending", "idle", "denied", "error"] as const) {
      expect(
        providerAvailability(provider({ chat: chatSlice, auth_kind: "oauth" }), false, oauthStatus(state)),
      ).toEqual({ tone: "off", reasonKey: "not_logged_in" });
    }
    // 状态缓存未载(null / 缺省)保守按未登录。
    expect(
      providerAvailability(provider({ chat: chatSlice, auth_kind: "oauth" }), false, null),
    ).toEqual({ tone: "off", reasonKey: "not_logged_in" });
    expect(providerAvailability(provider({ chat: chatSlice, auth_kind: "oauth" }), false))
      .toEqual({ tone: "off", reasonKey: "not_logged_in" });
  });
  it("auth_kind=oauth:端点全停用优先于 authorized → off/all_endpoints_disabled", () => {
    // review round-4 M-1:anyEnabled 判定必须排在 oauth 分支之前;否则用户
    // 停掉全部端点后状态点仍显示绿。
    expect(
      providerAvailability(
        provider({
          chat: { ...chatSlice, enabled: false },
          openai: { ...ep(false) },
          auth_kind: "oauth",
        }),
        false,
        oauthStatus("authorized"),
      ),
    ).toEqual({ tone: "off", reasonKey: "all_endpoints_disabled" });
  });
  it("非 oauth 条目:第三参被忽略,仍走 key 存在性旧逻辑", () => {
    expect(
      providerAvailability(provider({ chat: chatSlice }), false, oauthStatus("authorized")),
    ).toEqual({ tone: "off", reasonKey: "no_key" });
    expect(
      providerAvailability(provider({ chat: chatSlice, auth_kind: "api_key" }), true, oauthStatus("expired")),
    ).toEqual({ tone: "ok", reasonKey: "ok" });
  });
});

// 凭据闸(Phase 3 Task 4 裁决 1):8 处 gate 的空 key 假设替换 ——
// 内置 / 本地端点 / 显式 apiKey / 当前 active 模型的库 provider 为 oauth。
describe("hasUsableChatCredential", () => {
  const llm = (over: Partial<{ provider: "yunhou" | "openai-compatible"; baseUrl: string; apiKey: string }>) => ({
    provider: "openai-compatible" as const,
    baseUrl: "https://api.deepseek.com/v1",
    apiKey: "",
    ...over,
  });

  beforeEach(() => {
    useStore.setState({ modelLibraryProviders: [], activeModelId: "builtin" });
  });

  it("内置(yunhou)→ true", () => {
    expect(hasUsableChatCredential(llm({ provider: "yunhou" }))).toBe(true);
  });
  it("本地端点 → true", () => {
    expect(hasUsableChatCredential(llm({ baseUrl: "http://localhost:11434/v1" }))).toBe(true);
  });
  it("显式 apiKey → true", () => {
    expect(hasUsableChatCredential(llm({ apiKey: "sk-x" }))).toBe(true);
  });
  it("当前 active 模型对应的库 provider 为 oauth → true(不做 token 存在性检查)", () => {
    useStore.setState({
      modelLibraryProviders: [
        provider({ id: "p_oauth001", auth_kind: "oauth" }),
      ],
      activeModelId: "p_oauth001:deepseek-chat",
    });
    expect(hasUsableChatCredential(llm({}))).toBe(true);
  });
  it("OAuth active 即使有残留 apiKey:Chat 放行,API Key 凭据仍不可用", () => {
    useStore.setState({
      modelLibraryProviders: [
        provider({ id: "p_oauth001", auth_kind: "oauth" }),
      ],
      activeModelId: "p_oauth001:deepseek-chat",
    });
    const config = llm({
      apiKey: "sk-stale",
      baseUrl: "https://api.kimi.com/coding/v1",
    });
    expect(hasUsableApiKeyCredential(config)).toBe(false);
    expect(hasUsableChatCredential(config)).toBe(true);
  });
  it("镜像未载 / 无对应 provider / 非 oauth → false(保守回旧行为)", () => {
    expect(hasUsableChatCredential(llm({}))).toBe(false);
    useStore.setState({
      modelLibraryProviders: [provider({ id: "p_oauth001" })],
      activeModelId: "p_oauth001:deepseek-chat",
    });
    expect(hasUsableChatCredential(llm({}))).toBe(false);
    useStore.setState({
      modelLibraryProviders: [provider({ id: "p_oauth001", auth_kind: "oauth" })],
      activeModelId: "p_other000:deepseek-chat",
    });
    expect(hasUsableChatCredential(llm({}))).toBe(false);
  });
});

describe("builtinAvailability", () => {
  it("登录 + 付费 → ok", () => {
    expect(builtinAvailability(true, true)).toEqual({ tone: "ok", reasonKey: "ok" });
  });
  it("未登录 → not_logged_in;登录未付费 → not_paid", () => {
    expect(builtinAvailability(false, false).reasonKey).toBe("not_logged_in");
    expect(builtinAvailability(true, false).reasonKey).toBe("not_paid");
  });
});

describe("boundAgentIds", () => {
  it("反查 bindings,只统计 via_gateway === true 的绑定,按 agent_id 字典序", () => {
    // 2026-10-16(Task 6/7):bindings 值是 { provider_id, model_id,
    // via_gateway } 对象形状。2026-10-15 UI 收敛(§20.5):via !== true
    // 的绑定只是占位(Revoke,库模型不直达该 agent),「在用」标签只认
    // via=true;null(未回填的老 binding,正常读路径已回填、这里容错)
    // 按「不在用」处理。
    expect(
      boundAgentIds("p_1", {
        "kimi-code": { provider_id: "p_1", model_id: "k2", via_gateway: true },
        "claude-code": { provider_id: "p_1", model_id: "k2", via_gateway: true },
        codex: { provider_id: "p_2", model_id: "g", via_gateway: true },
        opencode: { provider_id: "p_1", model_id: "k2", via_gateway: false },
      }),
    ).toEqual(["claude-code", "kimi-code"]);
  });

  it("via_gateway=false / null 的绑定不算「在用」", () => {
    expect(
      boundAgentIds("p_1", {
        "kimi-code": { provider_id: "p_1", model_id: "k2", via_gateway: false },
        "claude-code": { provider_id: "p_1", model_id: null, via_gateway: null },
      }),
    ).toEqual([]);
  });
});

// 2026-10-19(全量模型目录 Task 15):网关目录合并 —— 库 (provider, model) 为行
// 全集,gateway_get_status.catalog 状态行按 `<provider_id>:<model_id>` 补充
// alias / credential_ready / adapter 等路由真相;排序与 Rust
// `project_catalog_rows` 写入桶一致(绑定 provider → 同协议原生 → 适配)。
describe("mergeGatewayCatalog", () => {
  const anthroEp = { base_url: "https://api.deepseek.com/anthropic" };
  const openaiEp = (wire?: string) => ({
    base_url: "https://api.deepseek.com/v1",
    ...(wire ? { wire } : {}),
  });
  const lib = (
    id: string,
    name: string,
    models: {
      id: string;
      slug?: string;
      enabled?: boolean;
      capabilities?: string[];
      /** 2026-11-21(Responses→Chat):模型级「Responses 经 Chat 转发」强制键。 */
      responses_via_chat?: boolean;
      /** 2026-10-22(review F4):显式声明 + Rust 算出的有效值。 */
      thinking?: boolean;
      effective_thinking?: boolean;
      /** 2026-10-24(review):视觉三态声明(auto / on / off)。 */
      vision?: "auto" | "on" | "off";
    }[],
    over: Partial<ModelProvider> = {},
  ): ModelProvider => ({
    id,
    name,
    chat: null,
    anthropic: anthroEp,
    openai: openaiEp("both"),
    models: models.map((m) => ({ ...m })),
    ...over,
  });
  /** 17 字段状态行(GatewayCatalogRowWire 形状)默认值 + 覆盖。 */
  const statusRow = (
    provider_id: string,
    model_id: string,
    over: Record<string, unknown> = {},
  ) => ({
    provider_id,
    model_id,
    provider_name: "X",
    display_name: `${provider_id} (${model_id})`,
    alias: `kaya/${provider_id}-${model_id}`,
    anthropic: true,
    openai: true,
    openai_chat: true,
    openai_responses: true,
    enabled: true,
    credential_ready: true,
    context_window: null,
    max_output_tokens: null,
    vision: false,
    thinking: false,
    source: "auto",
    adapter: null,
    ...over,
  });

  it("以库为行全集:状态行补 alias / credential_ready / adapter,库 display_name 兜底", async () => {
    const { mergeGatewayCatalog } = await import("../modelStatus");
    const providers = [lib("p1", "DeepSeek", [{ id: "m1", slug: "deepseek" }])];
    const status = {
      catalog: [
        statusRow("p1", "m1", {
          provider_name: "DeepSeek",
          display_name: "DeepSeek (m1)",
          alias: "kaya/deepseek",
          adapter: "responses_to_chat",
          credential_ready: false,
        }),
      ],
    };
    const rows = mergeGatewayCatalog(
      { providers, bindings: {}, agentId: "claude-code" },
      status,
    );
    expect(rows).toHaveLength(1);
    expect(rows[0]).toMatchObject({
      key: "p1:m1",
      display_name: "DeepSeek (m1)",
      alias: "kaya/deepseek",
      adapter: "responses_to_chat",
      credential_ready: false,
    });
  });

  it("thinking:状态行优先;缺状态行时用 Rust 算出的有效值 effective_thinking(2026-10-22)", async () => {
    const { mergeGatewayCatalog } = await import("../modelStatus");
    const providers = [
      lib("p1", "DeepSeek", [
        // 有效值由 Rust 算好(显式声明 > capabilities > 目录 reasoning 蒸馏)。
        { id: "m1", capabilities: ["thinking"], effective_thinking: true },
        { id: "m2", capabilities: ["always_thinking"], effective_thinking: true },
        { id: "m3" },
        // 显式否定:能力词表里没有 thinking,但用户取消过勾选 → 有效值 false。
        { id: "m4", thinking: false, effective_thinking: false },
      ]),
    ];
    // 有状态行:以状态行为准(m1 库里有声明,但状态行说 false → false;
    // m2 状态行 true 覆盖库空声明)。
    const status = {
      catalog: [
        statusRow("p1", "m1", { thinking: false }),
        statusRow("p1", "m2", { thinking: true }),
      ],
    };
    const rows = mergeGatewayCatalog(
      { providers, bindings: {}, agentId: "claude-code" },
      status,
    );
    const byKey = new Map(rows.map((r) => [r.key, r.thinking]));
    expect(byKey.get("p1:m1")).toBe(false);
    expect(byKey.get("p1:m2")).toBe(true);
    // m3 无状态行、无有效值 → false。
    expect(byKey.get("p1:m3")).toBe(false);
    // 无状态行(网关未跑):用 Rust 算出的有效值 —— 网关一关,目录蒸馏
    // 值的模型徽标不再消失(此前前端手推 capabilities,与 Rust 分叉)。
    const offline = mergeGatewayCatalog({ providers, bindings: {}, agentId: "claude-code" }, null);
    const offByKey = new Map(offline.map((r) => [r.key, r.thinking]));
    expect(offByKey.get("p1:m1")).toBe(true);
    expect(offByKey.get("p1:m2")).toBe(true);
    expect(offByKey.get("p1:m3")).toBe(false);
    expect(offByKey.get("p1:m4")).toBe(false);
  });

  it("缺状态行(网关未跑/行缺失)→ credential_ready=false,alias 从库 slug → legacy → provider_id 回退", async () => {
    const { mergeGatewayCatalog } = await import("../modelStatus");
    const providers = [
      lib("p1", "DeepSeek", [{ id: "m1", slug: "ds" }]),
      { ...lib("p2", "Kimi", [{ id: "m2" }], { legacy_entry_id: "m_legacy" }) },
      lib("p3", "Ollama", [{ id: "m3" }]),
    ];
    const rows = mergeGatewayCatalog(
      { providers, bindings: {}, agentId: "claude-code" },
      null,
    );
    expect(rows.map((r) => [r.key, r.alias, r.credential_ready])).toEqual([
      ["p1:m1", "kaya/ds", false],
      ["p2:m2", "kaya/m_legacy", false],
      ["p3:m3", "kaya/p3", false],
    ]);
  });

  it("排序:绑定 provider → 同协议原生 → 适配行;桶内 provider_name / model_id 字典序", async () => {
    const { mergeGatewayCatalog } = await import("../modelStatus");
    // 绑定 p2;m1 适配行;p3 只有 openai 切片(对 claude-code 不可服务)。
    const providers = [
      lib("p1", "Alpha", [{ id: "m1" }], { anthropic: null, openai: openaiEp("chat") }),
      lib("p2", "Beta", [{ id: "m2" }]),
      lib("p3", "Gamma", [{ id: "m3" }], { anthropic: null }),
    ];
    const bindings = {
      "claude-code": { provider_id: "p2", model_id: "m2", via_gateway: true },
    };
    const rows = mergeGatewayCatalog({ providers, bindings, agentId: "claude-code" }, null);
    // 桶 0(绑定 p2)→ 桶 3(不可服务,p1 Alpha 在 p3 Gamma 前,字典序)。
    expect(rows.map((r) => r.key)).toEqual(["p2:m2", "p1:m1", "p3:m3"]);
    // p1 的 chat 切片对 codex 衍生 Responses 适配行(无原生 Responses 时)。
    const codexRows = mergeGatewayCatalog({ providers, bindings, agentId: "codex" }, null);
    expect(codexRows.find((r) => r.key === "p1:m1")?.adapter).toBe("responses_to_chat");
    expect(codexRows.find((r) => r.key === "p2:m2")?.adapter).toBeNull();
  });

  // 2026-10-27(OpenAI ChatGPT 订阅):ChatGPT 行的三切片都落到**同一个**
  // Responses 上游 —— Chat 入站走 Chat→Responses 适配、Anthropic 入站走
  // Anthropic→Responses 适配、Responses 切片原生。网关状态缺失(网关未跑)
  // 时,库侧推导也必须认这两种**反向**适配(此前只可能标 responses_to_chat)。
  it("ChatGPT 行(缺状态行):库侧推导认 Chat→Responses / Anthropic→Responses 适配", async () => {
    const { mergeGatewayCatalog } = await import("../modelStatus");
    __setProviderCatalogCacheForTests([{ id: "openai-chatgpt", upstream_flavor: "chatgpt_responses", name: "Test", family: "openai", api: null, endpoints: {}, models: [], auth_kinds: ["oauth"], hidden: false }]);
    const chatgpt = lib("p_cgpt", "OpenAI ChatGPT", [{ id: "gpt-6.1-sol" }], {
      preset_id: "openai-chatgpt",
      chat: {
        base_url: "https://chatgpt.com/backend-api/codex",
        reasoning_model: null,
        thinking: "auto",
        max_context_messages: null,
      },
      anthropic: { base_url: "https://chatgpt.com/backend-api/codex" },
      openai: {
        base_url: "https://chatgpt.com/backend-api/codex",
        wire: "responses",
      },
    });
    const rows = mergeGatewayCatalog(
      { providers: [chatgpt], bindings: {}, agentId: "codex" },
      null,
    );
    expect(rows).toHaveLength(1);
    const row = rows[0]!;
    // 三切片都在(Chat / Anthropic / Responses)。
    expect(row.openai_chat).toBe(true);
    expect(row.openai_responses).toBe(true);
    expect(row.anthropic).toBe(true);
    // 反向适配全集:两个都在(一行同时有多个协议 → 单值字段表达不了)。
    expect(row.adapters).toContain("chat_to_responses");
    expect(row.adapters).toContain("anthropic_to_responses");
    // 单值 `adapter` 仍是 wire 兼容形态(非空即可,具体取值为 Rust
    // `catalog_row_wire` 的 Protocol 序首个带适配的切片)。
    expect(row.adapter).not.toBeNull();
    // 普通 provider 不受影响:不认反向适配。
    const plain = mergeGatewayCatalog(
      { providers: [lib("p1", "DeepSeek", [{ id: "m1" }])], bindings: {}, agentId: "codex" },
      null,
    );
    expect(plain[0]!.adapters).toEqual([]);
  });

  // 2026-11-21(Responses→Chat Task 2):模型级 `responses_via_chat` 的目录徽标
  // 与切片镜像(Rust `gateway_protocol_slice` OpenAiResponses 分支同口径)。
  it("responses_via_chat:强制行走 Chat 适配(即便有原生切片);强制但无 Chat → 无 Responses 切片;ChatGPT 行不受影响", async () => {
    const { mergeGatewayCatalog } = await import("../modelStatus");
    // p1:openai wire=both(原生 Responses 在)+ chat 切片;两行 —— m1 强制、
    // m2 未强制(同 provider 的原生对照)。
    const mixed = lib(
      "p1",
      "Mixed",
      [{ id: "m1", responses_via_chat: true }, { id: "m2" }],
      {
        chat: {
          base_url: "https://api.mixed.com/v1",
          reasoning_model: null,
          thinking: "auto",
          max_context_messages: null,
        },
        openai: openaiEp("both"),
      },
    );
    const rows = mergeGatewayCatalog(
      { providers: [mixed], bindings: {}, agentId: "codex" },
      null,
    );
    const flagged = rows.find((r) => r.key === "p1:m1")!;
    const native = rows.find((r) => r.key === "p1:m2")!;
    // 强制行:徽标 responses_to_chat,切片仍在(走 Chat 适配);
    // 原生同供模型:无适配徽标。
    expect(flagged.adapter).toBe("responses_to_chat");
    expect(flagged.openai_responses).toBe(true);
    expect(native.adapter).toBeNull();
    expect(native.openai_responses).toBe(true);
    // 强制但无 Chat 切片(openai wire=responses、chat 缺失 → Chat 基底为空)
    // :无 Responses 切片(不得偷偷回原生)。
    const forcedNoChat = lib("p2", "NoChat", [{ id: "m3", responses_via_chat: true }], {
      chat: null,
      openai: openaiEp("responses"),
    });
    const rows2 = mergeGatewayCatalog(
      { providers: [forcedNoChat], bindings: {}, agentId: "codex" },
      null,
    );
    expect(rows2[0]!.openai_responses).toBe(false);
    expect(rows2[0]!.adapter).toBeNull();
    // ChatGPT 行(未规范化 fixture 也带上偏好键):恒走原生,不认强制键。
    __setProviderCatalogCacheForTests([{ id: "openai-chatgpt", upstream_flavor: "chatgpt_responses", name: "Test", family: "openai", api: null, endpoints: {}, models: [], auth_kinds: ["oauth"], hidden: false }]);
    const chatgpt = lib("p_cgpt", "OpenAI ChatGPT", [{ id: "gpt-6.1-sol", responses_via_chat: true }], {
      preset_id: "openai-chatgpt",
      chat: {
        base_url: "https://chatgpt.com/backend-api/codex",
        reasoning_model: null,
        thinking: "auto",
        max_context_messages: null,
      },
      anthropic: { base_url: "https://chatgpt.com/backend-api/codex" },
      openai: {
        base_url: "https://chatgpt.com/backend-api/codex",
        wire: "responses",
      },
    });
    const rows3 = mergeGatewayCatalog(
      { providers: [chatgpt], bindings: {}, agentId: "codex" },
      null,
    );
    expect(rows3[0]!.openai_responses).toBe(true);
    expect(
      rows3[0]!.adapters.includes("responses_to_chat"),
    ).toBe(false);
    __resetProviderCatalogCacheForTests();
  });

  // 2026-11-21 Task 3(review):带实时状态行时徽标**以快照为准** ——
  // adapter:null 就是该快照里的 Responses 原生,不得被草稿 / 刚保存的库
  // 的 responses_via_chat 强制标记覆盖(保存瞬间徽标不得跳变);反向
  // 适配全集仅在对应快照切片可用时沿用库推导。
  it("状态行在时徽标以快照为准(库强制标记不覆盖快照原生);反向适配全集按快照切片过滤", async () => {
    const { agentCatalogRouteBadge, mergeGatewayCatalog } = await import("../modelStatus");
    __setProviderCatalogCacheForTests([{ id: "openai-chatgpt", upstream_flavor: "chatgpt_responses", name: "Test", family: "openai", api: null, endpoints: {}, models: [], auth_kinds: ["oauth"], hidden: false }]);
    // p1:库 m1 强制 responses_via_chat,但快照仍旧(原生)→ 徽标必须
    // 保持原生;快照刷成适配后徽标跟随快照(不受库强制标记左右)。
    const mixed = lib(
      "p1",
      "Mixed",
      [{ id: "m1", responses_via_chat: true }],
      {
        chat: {
          base_url: "https://api.mixed.com/v1",
          reasoning_model: null,
          thinking: "auto",
          max_context_messages: null,
        },
        openai: openaiEp("both"),
      },
    );
    const stale = mergeGatewayCatalog(
      { providers: [mixed], bindings: {}, agentId: "codex" },
      { catalog: [statusRow("p1", "m1", { adapter: null, openai_responses: true })] },
    );
    expect(stale[0]!.adapter).toBeNull();
    expect(stale[0]!.adapters).not.toContain("responses_to_chat");
    const fresh = mergeGatewayCatalog(
      { providers: [mixed], bindings: {}, agentId: "codex" },
      { catalog: [statusRow("p1", "m1", { adapter: "responses_to_chat" })] },
    );
    expect(fresh[0]!.adapter).toBe("responses_to_chat");
    expect(fresh[0]!.adapters).toContain("responses_to_chat");
    // ChatGPT 行:反向适配全集按**快照切片**过滤 —— 快照 openai_chat=false
    // 时 chat_to_responses 不得出现,anthropic 切片在 → anthropic 保留。
    const chatgpt = lib("p_cgpt", "OpenAI ChatGPT", [{ id: "gpt-6.1-sol" }], {
      preset_id: "openai-chatgpt",
      chat: {
        base_url: "https://chatgpt.com/backend-api/codex",
        reasoning_model: null,
        thinking: "auto",
        max_context_messages: null,
      },
      anthropic: { base_url: "https://chatgpt.com/backend-api/codex" },
      openai: {
        base_url: "https://chatgpt.com/backend-api/codex",
        wire: "responses",
      },
    });
    const rows = mergeGatewayCatalog(
      { providers: [chatgpt], bindings: {}, agentId: "codex" },
      {
        catalog: [
          statusRow("p_cgpt", "gpt-6.1-sol", {
            openai_chat: false,
            anthropic: true,
            adapter: "anthropic_to_responses",
          }),
        ],
      },
    );
    expect(rows[0]!.adapters).toContain("anthropic_to_responses");
    expect(rows[0]!.adapters).not.toContain("chat_to_responses");
    const nativeSnapshot = mergeGatewayCatalog(
      { providers: [chatgpt], bindings: {}, agentId: "codex" },
      {
        catalog: [
          statusRow("p_cgpt", "gpt-6.1-sol", {
            anthropic: true,
            adapter: null,
            adapters: [],
            responses_compact_passthrough: true,
            anthropic_count_tokens_passthrough: true,
          }),
        ],
      },
    )[0]!;
    expect(agentCatalogRouteBadge(nativeSnapshot, "claude-code")).toBe("nativeRoute");
    expect(nativeSnapshot.responses_compact_passthrough).toBe(true);
    expect(nativeSnapshot.anthropic_count_tokens_passthrough).toBe(true);
    __resetProviderCatalogCacheForTests();
  });

  it("状态目录独有的行(库中已删 provider)→ foreign 标记,排最后", async () => {
    const { mergeGatewayCatalog } = await import("../modelStatus");
    const providers = [lib("p1", "DeepSeek", [{ id: "m1" }])];
    const status = {
      catalog: [
        statusRow("p1", "m1", { provider_name: "DeepSeek" }),
        statusRow("p_ghost", "g1", { provider_name: "Ghost" }),
      ],
    };
    const rows = mergeGatewayCatalog(
      { providers, bindings: {}, agentId: "claude-code" },
      status,
    );
    expect(rows.map((r) => r.key)).toEqual(["p1:m1", "p_ghost:g1"]);
    expect(rows[1]!.foreign).toBe(true);
    expect(rows[0]!.foreign).toBe(false);
  });

  it("mergedRowReason:模型停用 > 协议不支持 > 缺少凭据;可用行返回 null", async () => {
    const { mergeGatewayCatalog, mergedRowReason } = await import("../modelStatus");
    const providers = [
      lib("p1", "DeepSeek", [{ id: "off", enabled: false }]),
      lib("p2", "OpenAIOnly", [{ id: "m2" }], { anthropic: null }),
      lib("p3", "NoCredential", [{ id: "m3" }]),
    ];
    const status = {
      catalog: [
        statusRow("p1", "off", { credential_ready: true }),
        statusRow("p2", "m2", { credential_ready: true, anthropic: false }),
        statusRow("p3", "m3", { credential_ready: false }),
      ],
    };
    const rows = mergeGatewayCatalog(
      { providers, bindings: {}, agentId: "claude-code" },
      status,
    );
    const byKey = Object.fromEntries(rows.map((r) => [r.key, r]));
    // 模型停用优先于一切(即使状态行声称有凭据)。
    expect(mergedRowReason(byKey["p1:off"]!, "claude-code")).toBe("modelDisabled");
    // anthropic 族 agent 遇到 openai-only 行 → 协议不支持(有端点)。
    expect(mergedRowReason(byKey["p2:m2"]!, "claude-code")).toBe("protocol");
    expect(mergedRowReason(byKey["p2:m2"]!, "codex")).toBeNull();
    // 全部端点缺失 → 端点缺失(区别于协议不支持)。
    expect(
      mergedRowReason(
        mergeGatewayCatalog(
          { providers: [lib("p4", "Empty", [{ id: "m4" }], { anthropic: null, openai: null })], bindings: {}, agentId: "claude-code" },
          null,
        )[0]!,
        "claude-code",
      ),
    ).toBe("noEndpoint");
    // 缺凭据排在协议判定之后(协议可服务才谈凭据)。
    expect(mergedRowReason(byKey["p3:m3"]!, "claude-code")).toBe("noCredential");
  });
  it("网关未运行(无状态行)时 vision 走目录蒸馏,与 Rust 同顺序(2026-10-24)", async () => {
    const { mergeGatewayCatalog } = await import("../modelStatus");
    const { __setProviderCatalogCacheForTests, __resetProviderCatalogCacheForTests } =
      await import("../providerCatalog");
    const providers = [
      lib("p1", "Acme", [
        { id: "acme-vision" },
        { id: "acme-text" },
        { id: "acme-plain" },
        { id: "force-off" },
      ], {
        preset_id: "acme",
      }),
    ];
    providers[0]!.models[3] = { id: "force-off", vision: "off" };
    __setProviderCatalogCacheForTests([
      {
        id: "acme",
        name: "Acme",
        family: "openai",
        api: "https://api.acme.example/v1",
        endpoints: { openai: { base_url: "https://api.acme.example/v1" } },
        models: [
          { id: "acme-vision", input_modalities: ["text", "image"] },
          { id: "acme-text", input_modalities: ["text"] },
          { id: "acme-plain" },
        ],
        auth_kinds: ["api_key"],
        hidden: false,
      },
    ]);
    const rows = mergeGatewayCatalog(
      { providers, bindings: {}, agentId: null },
      null,
    );
    const byId = (id: string) => rows.find((r) => r.model_id === id)!;
    expect(byId("acme-vision").vision).toBe(true);
    expect(byId("acme-text").vision).toBe(false);
    // 目录未知 → 继续查 LiteLLM;两侧都查不到 = 未知,按 Rust 投影口径
    // 算 false(2026-10-24 review:此前「未知不算否」会把未知判成支持,
    // 与 Rust / Composer 相反)。
    expect(byId("acme-plain").vision).toBe(false);
    // 用户显式 off 压过目录。
    expect(byId("force-off").vision).toBe(false);
    __resetProviderCatalogCacheForTests();
  });

  it("视觉徽标:显式声明压过目录,LiteLLM 作目录未知后的第二证据源(2026-10-24 review)", async () => {
    const { mergeGatewayCatalog } = await import("../modelStatus");
    const { __setProviderCatalogCacheForTests, __resetProviderCatalogCacheForTests } =
      await import("../providerCatalog");
    const providers = [
      lib("p1", "Acme", [
        // 目录说只有 text,用户显式声明支持。
        { id: "acme-text", vision: "on" },
        // 目录说含 image,用户显式声明不支持。
        { id: "acme-vision", vision: "off" },
        // 目录未知 → LiteLLM true / false / unknown 三档。
        { id: "gpt-4o" },
        { id: "deepseek-chat" },
        { id: "nonexistent-model-xyz" },
      ], {
        preset_id: "acme",
      }),
    ];
    __setProviderCatalogCacheForTests([
      {
        id: "acme",
        name: "Acme",
        family: "openai",
        api: "https://api.acme.example/v1",
        endpoints: { openai: { base_url: "https://api.acme.example/v1" } },
        models: [
          { id: "acme-vision", input_modalities: ["text", "image"] },
          { id: "acme-text", input_modalities: ["text"] },
        ],
        auth_kinds: ["api_key"],
        hidden: false,
      },
    ]);
    const rows = mergeGatewayCatalog({ providers, bindings: {}, agentId: null }, null);
    const byId = (id: string) => rows.find((r) => r.model_id === id)!;
    expect(byId("acme-text").vision, "显式 on 必须压过目录 text").toBe(true);
    expect(byId("acme-vision").vision, "显式 off 必须压过目录 image").toBe(false);
    expect(byId("gpt-4o").vision, "目录未知 → LiteLLM true").toBe(true);
    expect(byId("deepseek-chat").vision, "目录未知 → LiteLLM false").toBe(false);
    expect(byId("nonexistent-model-xyz").vision, "两侧都未知 → fail-safe false").toBe(
      false,
    );
    // 有状态行时状态行优先(与 Rust 投影逐项一致)。
    const withStatus = mergeGatewayCatalog(
      { providers, bindings: {}, agentId: null },
      {
        catalog: [
          statusRow("p1", "nonexistent-model-xyz", { vision: true }),
          statusRow("p1", "gpt-4o", { vision: false }),
        ],
      },
    );
    const byIdWithStatus = (id: string) =>
      withStatus.find((r) => r.model_id === id)!;
    expect(byIdWithStatus("nonexistent-model-xyz").vision).toBe(true);
    expect(byIdWithStatus("gpt-4o").vision).toBe(false);
    __resetProviderCatalogCacheForTests();
  });

});

// ─── 2026-10-19 Task 16(Settings → 网关只读目录):agent 无关投影 ─────────
// servableAgentIds / mergedRowReasonGlobal / groupCatalogRows +
// mergeGatewayCatalog 的 agentId=null(agent 无关排序)模式。


describe("servableAgentIds / mergedRowReasonGlobal / groupCatalogRows(2026-10-19 Task 16)", () => {
  // 局部 fixture(与上文 mergeGatewayCatalog describe 内同款,作用域不复用)。
  const anthroEp = { base_url: "https://api.deepseek.com/anthropic" };
  const openaiEp = (wire?: string) => ({
    base_url: "https://api.deepseek.com/v1",
    ...(wire ? { wire } : {}),
  });
  const lib = (
    id: string,
    name: string,
    models: {
      id: string;
      slug?: string;
      enabled?: boolean;
      capabilities?: string[];
      /** 2026-11-21(Responses→Chat):模型级「Responses 经 Chat 转发」强制键。 */
      responses_via_chat?: boolean;
      /** 2026-10-22(review F4):显式声明 + Rust 算出的有效值。 */
      thinking?: boolean;
      effective_thinking?: boolean;
      /** 2026-10-24(review):视觉三态声明(auto / on / off)。 */
      vision?: "auto" | "on" | "off";
    }[],
    over: Partial<ModelProvider> = {},
  ): ModelProvider => ({
    id,
    name,
    chat: null,
    anthropic: anthroEp,
    openai: openaiEp("both"),
    models: models.map((m) => ({ ...m })),
    ...over,
  });
  /** 17 字段状态行(GatewayCatalogRowWire 形状)默认值 + 覆盖。 */
  const statusRow = (
    provider_id: string,
    model_id: string,
    over: Record<string, unknown> = {},
  ) => ({
    provider_id,
    model_id,
    provider_name: "X",
    display_name: `${provider_id} (${model_id})`,
    alias: `kaya/${provider_id}-${model_id}`,
    anthropic: true,
    openai: true,
    openai_chat: true,
    openai_responses: true,
    enabled: true,
    credential_ready: true,
    context_window: null,
    max_output_tokens: null,
    vision: false,
    thinking: false,
    source: "auto",
    adapter: null,
    ...over,
  });

  it("servableAgentIds:anthropic+chat 切片(无原生 responses)→ claude-code / kimi-code / opencode,不含 codex", async () => {
    const { servableAgentIds } = await import("../modelStatus");
    expect(
      servableAgentIds({
        anthropic: true,
        openai_chat: true,
        openai_responses: false,
      }),
    ).toEqual(["claude-code", "kimi-code", "opencode"]);
  });

  it("servableAgentIds:含 responses 切片 → 四家齐全;openai 全无 → 只 claude-code;全无 → 空", async () => {
    const { servableAgentIds } = await import("../modelStatus");
    expect(
      servableAgentIds({
        anthropic: true,
        openai_chat: true,
        openai_responses: true,
      }),
    ).toEqual(["claude-code", "kimi-code", "opencode", "codex"]);
    expect(
      servableAgentIds({
        anthropic: true,
        openai_chat: false,
        openai_responses: false,
      }),
    ).toEqual(["claude-code"]);
    expect(
      servableAgentIds({
        anthropic: false,
        openai_chat: false,
        openai_responses: false,
      }),
    ).toEqual([]);
  });

  it("mergedRowReasonGlobal:模型停用 > 无 agent 可服务(端点缺失)> 缺少凭据;凭据仅在网关在跑时才算", async () => {
    const { mergeGatewayCatalog, mergedRowReasonGlobal } = await import("../modelStatus");
    const providers = [
      lib("p1", "Off", [{ id: "m1", enabled: false }]),
      lib("p2", "OpenAIOnly", [{ id: "m2" }], { anthropic: null }),
      lib("p3", "NoCredential", [{ id: "m3" }]),
      lib("p4", "Empty", [{ id: "m4" }], { anthropic: null, openai: null }),
    ];
    const status = {
      catalog: [
        statusRow("p1", "m1", { credential_ready: true }),
        statusRow("p2", "m2", { credential_ready: true, anthropic: false }),
        statusRow("p3", "m3", { credential_ready: false }),
        statusRow("p4", "m4", {
          credential_ready: true,
          anthropic: false,
          openai: false,
          openai_chat: false,
          openai_responses: false,
        }),
      ],
    };
    const rows = mergeGatewayCatalog({ providers, bindings: {}, agentId: null }, status);
    const byKey = Object.fromEntries(rows.map((r) => [r.key, r]));
    expect(mergedRowReasonGlobal(byKey["p1:m1"]!, true)).toBe("modelDisabled");
    // openai 切片在 → kimi-code / opencode 可服务 → 可用。
    expect(mergedRowReasonGlobal(byKey["p2:m2"]!, true)).toBeNull();
    expect(mergedRowReasonGlobal(byKey["p3:m3"]!, true)).toBe("noCredential");
    // 网关在跑才判缺凭据;未跑时凭据状态未知 → 不算原因。
    expect(mergedRowReasonGlobal(byKey["p3:m3"]!, false)).toBeNull();
    expect(mergedRowReasonGlobal(byKey["p4:m4"]!, true)).toBe("noEndpoint");
  });

  it("mergeGatewayCatalog agentId=null:不提升绑定 provider、无「该 agent 不可服务」桶,适配行仍单独成桶", async () => {
    const { mergeGatewayCatalog } = await import("../modelStatus");
    const providers = [
      lib("p1", "Alpha", [{ id: "m1" }], { anthropic: null, openai: openaiEp("chat") }),
      lib("p2", "Beta", [{ id: "m2" }]),
      lib("p3", "Gamma", [{ id: "m3" }], { anthropic: null }),
    ];
    const bindings = {
      "claude-code": { provider_id: "p2", model_id: "m2", via_gateway: true },
    };
    const rows = mergeGatewayCatalog({ providers, bindings, agentId: null }, null);
    // 桶序:原生行(p2/p3,provider_name 字典序)在前,适配行(p1)在后;
    // 无绑定提升(p2 不因 claude-code 绑定排前)。
    expect(rows.map((r) => r.key)).toEqual(["p2:m2", "p3:m3", "p1:m1"]);
    expect(rows.find((r) => r.key === "p1:m1")?.adapter).toBe("responses_to_chat");
    // 对照:claude-code 模式下 p1 落桶 3(不可服务)、p2 桶 0(绑定提升)。
    const agentRows = mergeGatewayCatalog({ providers, bindings, agentId: "claude-code" }, null);
    expect(agentRows.map((r) => r.key)).toEqual(["p2:m2", "p1:m1", "p3:m3"]);
  });

  it("groupCatalogRows:相邻同 provider 归一组,foreign 行自然成末组", async () => {
    const { groupCatalogRows, mergeGatewayCatalog } = await import("../modelStatus");
    const providers = [lib("p1", "DeepSeek", [{ id: "m1" }]), lib("p2", "Kimi", [{ id: "m2" }])];
    const status = {
      catalog: [
        statusRow("p1", "m1", { provider_name: "DeepSeek" }),
        statusRow("p2", "m2", { provider_name: "Kimi" }),
        statusRow("p_ghost", "g1", { provider_name: "Ghost" }),
      ],
    };
    const rows = mergeGatewayCatalog({ providers, bindings: {}, agentId: null }, status);
    const groups = groupCatalogRows(rows);
    expect(groups.map((g) => g.providerId)).toEqual(["p1", "p2", "p_ghost"]);
    expect(groups[0]!.providerName).toBe("DeepSeek");
    expect(groups[2]!.rows[0]!.foreign).toBe(true);
  });
});
