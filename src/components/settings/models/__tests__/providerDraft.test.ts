// providerDraft 纯函数测试(2026-10-21 上下文窗口修复)——
// 目录预填 → 草稿 → 落库的全链路透传:上下文窗口既不能被静默洗掉,
// 也不能凭空造出值。

import { afterEach, beforeEach, describe, expect, it } from "vitest";
import {
  catalogToProvider,
  normalizeProviderDraft,
  orderEfforts,
  providerToDraft,
  sameProviderDraft,
  stripThinkingCapabilities,
  type ProviderDraft,
} from "../providerDraft";
import { __setProviderCatalogCacheForTests, __resetProviderCatalogCacheForTests, type CatalogProvider } from "../../../../lib/providerCatalog";
import type { ModelProvider } from "../../../../lib/modelLibrary";

function catalog(overrides: Partial<CatalogProvider> = {}): CatalogProvider {
  return {
    id: "kimi-code-plan-cn",
    name: "Kimi Code Plan",
    family: "openai",
    api: "https://api.kimi.com/coding/v1",
    endpoints: {
      chat: { base_url: "https://api.kimi.com/coding/v1" },
    },
    models: [
      { id: "kimi-for-coding", vision: true, context_window: 1048576, max_output_tokens: 32768 },
      { id: "k3", context_window: 1048576 },
      { id: "no-window" },
    ],
    auth_kinds: ["api_key"],
    hidden: false,
    ...overrides,
  };
}

describe("catalogToProvider — 目录预填上下文窗口", () => {
  it("思考档位只预填计算字段,不冻结成用户显式声明", () => {
    const provider = catalogToProvider(
      catalog({
        models: [{ id: "reasoner", thinking: true, thinking_efforts: ["low", "high"] }],
      }),
      "p_1234abcd",
    );
    expect(provider.models[0]?.effective_thinking_efforts).toEqual(["low", "high"]);
    expect(provider.models[0]?.thinking_efforts).toBeUndefined();
    expect(provider.models[0]?.thinking_default).toBeUndefined();
  });

  it("目录带的 context_window 预填进库草稿", () => {
    const provider = catalogToProvider(catalog(), "p_1234abcd");
    const byId = (id: string) => provider.models.find((m) => m.id === id);
    expect(byId("kimi-for-coding")?.context_window).toBe(1048576);
    expect(byId("k3")?.context_window).toBe(1048576);
  });

  it("目录没有窗口值的模型不落该键(留空 = 回退缺省常量)", () => {
    const provider = catalogToProvider(catalog(), "p_1234abcd");
    const row = provider.models.find((m) => m.id === "no-window");
    expect(row).toBeDefined();
    expect(row?.context_window).toBeUndefined();
    expect("context_window" in (row ?? {})).toBe(false);
  });

  it("目录 < 1K 的窗口值不预填(与 Rust 防呆收口同口径)", () => {
    const provider = catalogToProvider(
      catalog({
        models: [{ id: "whisper", context_window: 448 }],
      }),
      "p_1234abcd",
    );
    const row = provider.models.find((m) => m.id === "whisper");
    expect(row).toBeDefined();
    expect(row?.context_window).toBeUndefined();
  });

  it("目录带的 max_output_tokens 预填进库草稿(2026-10-21 review 阻塞修复)", () => {
    const provider = catalogToProvider(catalog(), "p_1234abcd");
    const byId = (id: string) => provider.models.find((m) => m.id === id);
    expect(byId("kimi-for-coding")?.max_output_tokens).toBe(32768);
    // 目录没有输出上限的模型不落该键(未知 = 下游回退保守缺省,绝不写 0)。
    const row = byId("k3");
    expect(row?.max_output_tokens).toBeUndefined();
    expect("max_output_tokens" in (row ?? {})).toBe(false);
  });

  it("目录 max_output_tokens 为 0 不预填(0 =「未知」的误填形态)", () => {
    const provider = catalogToProvider(
      catalog({
        models: [{ id: "m1", max_output_tokens: 0 }],
      }),
      "p_1234abcd",
    );
    const row = provider.models.find((m) => m.id === "m1");
    expect(row).toBeDefined();
    expect(row?.max_output_tokens).toBeUndefined();
  });
});

describe("catalogToProvider — 认证方式默认值(2026-10-27 OpenAI ChatGPT 订阅)", () => {
  it("oauth-only 目录条目实例化时默认 OAuth(ChatGPT 订阅只有 OAuth 一条路)", () => {
    const provider = catalogToProvider(
      catalog({
        id: "openai-chatgpt",
        name: "OpenAI ChatGPT 订阅(Codex)",
        auth_kinds: ["oauth"],
      }),
      "p_1234abcd",
    );
    expect(provider.auth_kind).toBe("oauth");
  });

  it("同时支持两种认证方式的条目维持 api_key 默认(用户可自行切换)", () => {
    const provider = catalogToProvider(
      catalog({ id: "kimi-code-plan-cn", auth_kinds: ["api_key", "oauth"] }),
      "p_1234abcd",
    );
    expect(provider.auth_kind).toBeUndefined();
  });

  it("只有 api_key 的条目不写 auth_kind(读侧视同 api_key)", () => {
    const provider = catalogToProvider(
      catalog({ id: "deepseek", auth_kinds: ["api_key"] }),
      "p_1234abcd",
    );
    expect(provider.auth_kind).toBeUndefined();
  });
});

describe("草稿 ↔ 库:context_window 透传", () => {
  const base: ModelProvider = {
    id: "p_1234abcd",
    name: "Kimi",
    chat: {
      base_url: "https://api.kimi.com/coding/v1",
      reasoning_model: null,
      thinking: "off",
      max_context_messages: 50,
    },
    anthropic: null,
    openai: null,
    models: [
      { id: "kimi-for-coding", enabled: true, source: "auto", context_window: 1048576 },
    ],
  };

  it("provider → 草稿 → 归一化:窗口值原样透传", () => {
    const draft = providerToDraft(base);
    expect(draft.models[0]?.context_window).toBe(1048576);
    const out = normalizeProviderDraft(
      { ...draft, apiKey: "" },
      base,
    );
    expect("provider" in out).toBe(true);
    if (!("provider" in out)) return;
    expect(out.provider.models[0]?.context_window).toBe(1048576);
  });

  it("草稿里清空窗口(留空)→ 归一化不落该键", () => {
    const draft = providerToDraft(base);
    draft.models[0] = { ...draft.models[0]!, context_window: null };
    const out = normalizeProviderDraft({ ...draft, apiKey: "" }, base);
    expect("provider" in out).toBe(true);
    if (!("provider" in out)) return;
    expect(out.provider.models[0]?.context_window).toBeUndefined();
  });
});

// 2026-10-22(review F6):模型行「思考」的显式声明必须能表达**否定** ——
// 取消勾选写 `thinking: false`(压过目录 reasoning 蒸馏),漏传就把用户
// 的「取消勾选」静默洗回「按目录支持」(控件状态与实际行为相反)。
describe("草稿 ↔ 库:thinking 显式声明透传(2026-10-22)", () => {
  const base: ModelProvider = {
    id: "p_1234abcd",
    name: "Kimi",
    chat: {
      base_url: "https://api.kimi.com/coding/v1",
      reasoning_model: null,
      thinking: "off",
      max_context_messages: 50,
    },
    anthropic: null,
    openai: null,
    models: [
      {
        id: "kimi-for-coding",
        enabled: true,
        source: "auto",
        capabilities: ["thinking"],
        effective_thinking: true,
      },
    ],
  };

  it("provider → 草稿:显式声明与有效值都带过来(有效值仅供展示)", () => {
    const draft = providerToDraft(base);
    expect(draft.models[0]?.effective_thinking).toBe(true);
    expect(draft.models[0]?.thinking).toBeUndefined();
  });

  it("勾选 / 取消勾选的显式声明落盘(true / false 都落)", () => {
    const draft = providerToDraft(base);
    draft.models[0] = { ...draft.models[0]!, thinking: true };
    const on = normalizeProviderDraft({ ...draft, apiKey: "" }, base);
    expect("provider" in on).toBe(true);
    if (!("provider" in on)) return;
    expect(on.provider.models[0]?.thinking).toBe(true);

    draft.models[0] = { ...draft.models[0]!, thinking: false };
    const off = normalizeProviderDraft({ ...draft, apiKey: "" }, base);
    expect("provider" in off).toBe(true);
    if (!("provider" in off)) return;
    expect(off.provider.models[0]?.thinking).toBe(false);
  });

  it("effective_thinking 是计算字段:保存时**不回写**(Rust 读路径自己算)", () => {
    const draft = providerToDraft(base);
    const out = normalizeProviderDraft({ ...draft, apiKey: "" }, base);
    expect("provider" in out).toBe(true);
    if (!("provider" in out)) return;
    expect("effective_thinking" in (out.provider.models[0] ?? {})).toBe(false);
  });
});

// 2026-10-24:思考档位(thinking_efforts / thinking_default)的草稿 ↔ 库
// 透传。显式声明落盘、有效档位**不回写**(Rust 读路径自己算)。
describe("思考档位词表", () => {
  it("ultra 排在 max 后，并与模型库共享词表同序", () => {
    expect(orderEfforts(["ultra", "high", "max", "low", "ultra"])).toEqual([
      "low",
      "high",
      "max",
      "ultra",
    ]);
  });
});

describe("草稿 ↔ 库:思考档位透传(2026-10-24)", () => {
  const base: ModelProvider = {
    id: "p_1234abcd",
    name: "Kimi",
    chat: {
      base_url: "https://api.kimi.com/coding/v1",
      reasoning_model: null,
      thinking: "off",
      max_context_messages: 50,
    },
    anthropic: null,
    openai: null,
    models: [
      {
        id: "kimi-for-coding",
        enabled: true,
        source: "auto",
        capabilities: ["thinking"],
        thinking: true,
        effective_thinking: true,
        thinking_efforts: ["low", "high", "max"],
        thinking_default: "high",
        effective_thinking_efforts: ["low", "high", "max"],
      },
    ],
  };

  it("provider → 草稿:显式集合 / 默认档 / 有效集合都带过来", () => {
    const draft = providerToDraft(base);
    expect(draft.models[0]?.thinking_efforts).toEqual(["low", "high", "max"]);
    expect(draft.models[0]?.thinking_default).toBe("high");
    expect(draft.models[0]?.effective_thinking_efforts).toEqual([
      "low",
      "high",
      "max",
    ]);
  });

  it("显式声明落盘;effective_thinking_efforts 不回写", () => {
    const draft = providerToDraft(base);
    draft.models[0] = {
      ...draft.models[0]!,
      thinking_efforts: ["low", "medium"],
      thinking_default: "medium",
    };
    const out = normalizeProviderDraft({ ...draft, apiKey: "" }, base);
    expect("provider" in out).toBe(true);
    if (!("provider" in out)) return;
    expect(out.provider.models[0]?.thinking_efforts).toEqual(["low", "medium"]);
    expect(out.provider.models[0]?.thinking_default).toBe("medium");
    expect("effective_thinking_efforts" in (out.provider.models[0] ?? {})).toBe(false);
  });

  it("清空档位 → 两个键都不落盘(回到按目录自动判断)", () => {
    const draft = providerToDraft(base);
    draft.models[0] = {
      ...draft.models[0]!,
      thinking_efforts: [],
      thinking_default: null,
    };
    const out = normalizeProviderDraft({ ...draft, apiKey: "" }, base);
    expect("provider" in out).toBe(true);
    if (!("provider" in out)) return;
    const row = out.provider.models[0] ?? {};
    expect("thinking_efforts" in row).toBe(false);
    expect("thinking_default" in row).toBe(false);
  });

  it("草稿判脏:档位或默认档改动必须算改动", () => {
    const draft: ProviderDraft = { ...providerToDraft(base), apiKey: "" };
    expect(sameProviderDraft(draft, draft)).toBe(true);
    const effortsChanged: ProviderDraft = {
      ...draft,
      models: draft.models.map((m) => ({ ...m, thinking_efforts: ["low"] })),
    };
    expect(sameProviderDraft(draft, effortsChanged)).toBe(false);
    const defaultChanged: ProviderDraft = {
      ...draft,
      models: draft.models.map((m) => ({ ...m, thinking_default: "low" })),
    };
    expect(sameProviderDraft(draft, defaultChanged)).toBe(false);
  });
});

// 2026-10-22(review S2-1):`thinking` 显式声明必须进草稿状态机 ——
// sameModelRows 必须区分明确不支持与未声明，才能在离开时保护草稿。
describe("草稿状态机:thinking 显式声明(2026-10-22 review S2-1)", () => {
  const base: ModelProvider = {
    id: "p_1234abcd",
    name: "Kimi",
    chat: {
      base_url: "https://api.kimi.com/coding/v1",
      reasoning_model: null,
      thinking: "off",
      max_context_messages: 50,
    },
    anthropic: null,
    openai: null,
    models: [
      { id: "kimi-for-coding", enabled: true, source: "auto" },
    ],
  };

  it("只改 thinking → 草稿判脏(切走时会弹丢弃确认)", () => {
    const draft = { ...providerToDraft(base), apiKey: "" };
    expect(sameProviderDraft(draft, draft)).toBe(true);
    const checked = {
      ...draft,
      models: draft.models.map((m) => ({ ...m, thinking: true })),
    };
    expect(sameProviderDraft(draft, checked)).toBe(false);
  });

  it("「显式否定」与「未声明」是两个态(取消勾选必须算改动)", () => {
    // 基线已显式 false
    const baseFalse: ModelProvider = {
      ...base,
      models: base.models.map((m) => ({ ...m, thinking: false })),
    };
    const dFalse = { ...providerToDraft(baseFalse), apiKey: "" };
    expect(dFalse.models[0]?.thinking).toBe(false);
    // 改成「未声明」(清除声明)也是改动
    const cleared = {
      ...dFalse,
      models: dFalse.models.map((m) => ({ ...m, thinking: undefined })),
    };
    expect(sameProviderDraft(dFalse, cleared)).toBe(false);
    // 未声明 → 显式 false 也是改动(两个态不能混同)
    const dNone = { ...providerToDraft(base), apiKey: "" };
    const toFalse = {
      ...dNone,
      models: dNone.models.map((m) => ({ ...m, thinking: false })),
    };
    expect(sameProviderDraft(dNone, toFalse)).toBe(false);
  });


});

// 2026-10-22(本轮补):「清除声明」原先只摘 `thinking` 键 —— 但
// `capabilities` 里的思考词条(preset 实例化 / 在线发现预填的目录
// reasoning 投影;旧版本用户手勾的旧复选框也写它)是**另一路**思考来源,
// Rust 的有效值优先级链是「显式声明 > capabilities > 目录蒸馏」→ 只摘
// 键的话有效值仍是 true,按钮看起来毫无反应。
// 摘词条的动作放在**前端草稿侧**(Rust 写盘漏斗不动:`thinking` 缺席时
// 保留词条,对「前端摘过」与「旧库遗留词条」都成立)。
describe("「清除声明」:capabilities 思考词条一并摘掉(2026-10-22)", () => {
  const base: ModelProvider = {
    id: "p_1234abcd",
    name: "Kimi",
    chat: {
      base_url: "https://api.kimi.com/coding/v1",
      reasoning_model: null,
      thinking: "off",
      max_context_messages: 50,
    },
    anthropic: null,
    openai: null,
    models: [
      {
        id: "kimi-for-coding",
        enabled: true,
        source: "auto",
        capabilities: ["thinking", "image_in", "tool_use"],
        effective_thinking: true,
      },
    ],
  };

  it("stripThinkingCapabilities:只摘思考词条,其它词条保留", () => {
    expect(stripThinkingCapabilities(["thinking", "image_in", "always_thinking"])).toEqual([
      "image_in",
    ]);
    // 只剩思考词条 → 整个键摘掉(空数组不落盘)。
    expect(stripThinkingCapabilities(["thinking"])).toBeUndefined();
    expect(stripThinkingCapabilities([])).toBeUndefined();
    expect(stripThinkingCapabilities(undefined)).toBeUndefined();
  });

  it("清除声明后的行:载荷不含 thinking / effective_thinking,capabilities 无思考词条", () => {
    const draft = { ...providerToDraft(base), apiKey: "" };
    // 模拟 UI 的「清除声明」三步:摘 thinking 键、摘 capabilities 思考
    // 词条、把本地 effective_thinking 清成「未知」。
    const cleared = {
      ...draft,
      models: draft.models.map((m) => {
        const next = { ...m };
        delete next.thinking;
        delete next.effective_thinking;
        const caps = stripThinkingCapabilities(next.capabilities);
        if (caps) next.capabilities = caps;
        else delete next.capabilities;
        return next;
      }),
    };
    const out = normalizeProviderDraft(cleared, base);
    expect("provider" in out).toBe(true);
    if (!("provider" in out)) return;
    const row = out.provider.models[0] ?? {};
    // 键不在 = 未声明(Rust 侧「保留旧值」的语义由前端整行替换承担)。
    expect("thinking" in row).toBe(false);
    // 计算字段永不回传。
    expect("effective_thinking" in row).toBe(false);
    // capabilities 整数组透传:思考词条已摘,其它词条保留。
    expect(row.capabilities).toEqual(["image_in", "tool_use"]);
  });
});

// 2026-10-28(OpenAI ChatGPT 订阅固定契约):ChatGPT 条目的端点由 Rust 写盘
// 漏斗规范回 canonical —— 前端**不得**因为端点不完整 / 非法 / 全停用而拦下
// 保存(否则「端点坏了 → 改不动 → 永远保存不了」的死锁)。前端只负责
// 「把草稿原样交给 Rust」,不复制 canonical URL(单一事实源在目录)。
describe("normalizeProviderDraft — ChatGPT 固定契约(2026-10-28)", () => {
  beforeEach(() => {
    __resetProviderCatalogCacheForTests();
    __setProviderCatalogCacheForTests([catalog({ id: "openai-chatgpt", upstream_flavor: "chatgpt_responses" })]);
  });
  afterEach(__resetProviderCatalogCacheForTests);
  const chatgptDraft = (over: Partial<ProviderDraft> = {}): ProviderDraft => ({
    id: "p_cgpt0001",
    name: "OpenAI ChatGPT",
    apiKey: "",
    authKind: "oauth",
    preset_id: "openai-chatgpt",
    chat: {
      base_url: "https://chatgpt.com/backend-api/codex",
      reasoning_model: null,
      thinking: "auto",
      max_context_messages: 50,
    },
    anthropic: { base_url: "https://chatgpt.com/backend-api/codex" },
    openai: {
      base_url: "https://chatgpt.com/backend-api/codex",
      wire: "responses",
    },
    models: [{ id: "gpt-6.1-sol", enabled: true, vision: "auto", source: "auto" }],
    ...over,
  });

  it("三切片全停用 → 仍能归一成 provider(不返回 none)", () => {
    const out = normalizeProviderDraft(
      chatgptDraft({
        chat: {
          base_url: "https://chatgpt.com/backend-api/codex",
          reasoning_model: null,
          thinking: "auto",
          max_context_messages: 50,
          enabled: false,
        },
        anthropic: { base_url: "https://chatgpt.com/backend-api/codex", enabled: false },
        openai: {
          base_url: "https://chatgpt.com/backend-api/codex",
          wire: "responses",
          enabled: false,
        },
      }),
      null,
    );
    expect("provider" in out).toBe(true);
  });

  it("端点 URL 为空 / 非法 → 仍能归一成 provider(不返回 incomplete / invalidUrl)", () => {
    for (const bad of ["", "not-a-url"]) {
      const out = normalizeProviderDraft(
        chatgptDraft({
          chat: {
            base_url: bad,
            reasoning_model: null,
            thinking: "auto",
            max_context_messages: 50,
          },
          anthropic: { base_url: bad },
          openai: { base_url: bad, wire: "responses" },
        }),
        null,
      );
      expect("provider" in out).toBe(true);
    }
  });

  it("普通 provider 的同类输入仍返回原错误(校验不被放宽)", () => {
    const plain = (over: Partial<ProviderDraft> = {}): ProviderDraft => ({
      ...chatgptDraft({ preset_id: "deepseek", authKind: "api_key" }),
      ...over,
    });
    // 全停用 → none
    expect(
      normalizeProviderDraft(
        plain({
          chat: {
            base_url: "https://api.deepseek.com",
            reasoning_model: null,
            thinking: "auto",
            max_context_messages: 50,
            enabled: false,
          },
          anthropic: { base_url: "https://api.deepseek.com", enabled: false },
          openai: { base_url: "https://api.deepseek.com/v1", enabled: false },
        }),
        null,
      ),
    ).toEqual({ error: "none" });
    // URL 为空 → incomplete
    expect(
      normalizeProviderDraft(
        plain({
          anthropic: { base_url: "" },
          openai: { base_url: "https://api.deepseek.com/v1" },
        }),
        null,
      ),
    ).toEqual({ error: "incomplete" });
    // URL 非法 → invalidUrl
    expect(
      normalizeProviderDraft(
        plain({
          anthropic: { base_url: "not-a-url" },
          openai: { base_url: "https://api.deepseek.com/v1" },
        }),
        null,
      ),
    ).toEqual({ error: "invalidUrl" });
  });
});

// 2026-11-21(Responses→Chat Task 2):模型行 `responses_via_chat` 的草稿语义 —
// 只送 `true`(未配置 ≡ false)，显式清除摘键。
describe("草稿 ↔ 库:responses_via_chat 透传(2026-11-21)", () => {
  const base: ModelProvider = {
    id: "p_1234abcd",
    name: "Mixed",
    chat: {
      base_url: "https://api.mixed.com/v1",
      reasoning_model: null,
      thinking: "off",
      max_context_messages: 50,
    },
    anthropic: null,
    openai: { base_url: "https://api.mixed.com/v1", wire: "both" },
    models: [
      { id: "m-native" },
      { id: "m-flagged", responses_via_chat: true },
    ],
  };

  it("provider → 草稿 → 归一化:仅 true 透传,其余行不带该键", () => {
    const draft = providerToDraft(base);
    expect(draft.models[0]?.responses_via_chat).toBeUndefined();
    expect(draft.models[1]?.responses_via_chat).toBe(true);
    const out = normalizeProviderDraft({ ...draft, apiKey: "" }, base);
    expect("provider" in out).toBe(true);
    if (!("provider" in out)) return;
    expect(out.provider.models[0]?.responses_via_chat).toBeUndefined();
    expect(out.provider.models[1]?.responses_via_chat).toBe(true);
    // 未配置 ≡ false:不送 false(与 Rust 仅 true 落盘同口径)。
    expect(JSON.stringify(out.provider.models[0])).not.toContain("responses_via_chat");
  });

  it("勾选算脏、清除摘键:normalize 后缺省不落盘", () => {
    const draft: ProviderDraft = { ...providerToDraft(base), apiKey: "" };
    const withOverride: ProviderDraft = {
      ...draft,
      models: draft.models.map((m, i) =>
        i === 0 ? { ...m, responses_via_chat: true } : m,
      ),
    };
    expect(sameProviderDraft(draft, withOverride)).toBe(false);
    // 清除(已启用行取消勾选 → undefined):归一化后该键缺席。
    const cleared: ProviderDraft = {
      ...draft,
      models: draft.models.map((m) => {
        if (m.responses_via_chat !== true) return m;
        const next = { ...m };
        delete next.responses_via_chat;
        return next;
      }),
    };
    const out = normalizeProviderDraft(cleared, base);
    expect("provider" in out).toBe(true);
    if (!("provider" in out)) return;
    expect(
      out.provider.models.every((m) => m.responses_via_chat === undefined),
    ).toBe(true);
  });
});
