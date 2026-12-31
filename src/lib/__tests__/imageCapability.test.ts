// 模型看图(vision)能力判定测试(2026-10-02 粘贴图片 P1 初版;
// 2026-10-03 设计修订整文件重写,spec
// docs/superpowers/specs/2026-10-02-chat-image-paste-design.md §2.3
// 能力闸的 2026-10-03 修订段):
// - 内置链路(provider = "yunhou")恒 builtinBlocked(fail-closed),
//   不受 vision 声明影响;
// - BYOK 三层判定:用户三态声明(on/off)压过查表;auto = 查 LiteLLM
//   蒸馏快照(src/lib/data/litellmVision.json)精确匹配,查不到 →
//   unknown。不再做子串匹配(真实数据表,子串猜是被否决的设计)。
import { describe, it, expect } from "vitest";
import {
  catalogVisionLookup,
  imageCapability,
  litellmVisionLookup,
} from "../imageCapability";
import {
  __resetProviderCatalogCacheForTests,
  __setProviderCatalogCacheForTests,
  type CatalogProvider,
} from "../providerCatalog";
import type { VisionKind } from "../modelLibrary";

const byok = (model: string, vision: VisionKind = "auto") =>
  imageCapability({
    provider: "openai-compatible",
    byokModel: model,
    builtinModelId: "",
    builtinDisplayName: "",
    vision,
  });

describe("imageCapability(内置链路:与模型库同一视觉能力判定链)", () => {
  it("provider=yunhou 恒 builtinBlocked=false，按目录/LiteLLM 精确查表，未知回退 unknown", () => {
    const visionCap = imageCapability({
      provider: "yunhou",
      byokModel: "deepseek-chat",
      builtinModelId: "gpt-4o",
      builtinDisplayName: "GPT-4o",
      vision: "auto",
    });
    expect(visionCap.builtinBlocked).toBe(false);
    expect(visionCap.support).toBe("yes");
    expect(visionCap.modelLabel).toBe("GPT-4o");

    const unknownCap = imageCapability({
      provider: "yunhou",
      byokModel: "gpt-4o",
      builtinModelId: "custom-builtin-model",
      builtinDisplayName: "Custom Builtin",
      vision: "auto",
    });
    expect(unknownCap.builtinBlocked).toBe(false);
    expect(unknownCap.support).toBe("unknown");

    const followDefaultUnknown = imageCapability({
      provider: "yunhou",
      byokModel: "gpt-4o",
      builtinModelId: "",
      builtinDisplayName: "",
      vision: "auto",
    });
    expect(followDefaultUnknown.builtinBlocked).toBe(false);
    expect(followDefaultUnknown.support).toBe("unknown");
  });

  it("内置跟随默认时命中目录 default 条目并沿用视觉能力链", () => {
    const cap = imageCapability({
      provider: "yunhou",
      byokModel: "",
      builtinModelId: "",
      builtinDisplayName: "默认模型",
      vision: "auto",
      builtinCatalogModels: [
        { id: "gpt-4o", provider: "openai", default: true },
      ],
    });
    expect(cap.builtinBlocked).toBe(false);
    expect(cap.support).toBe("yes");
    expect(cap.modelLabel).toBe("默认模型");
  });

  it("内置目录携带服务端 supports_vision 时优先于本地表，用户显式 on/off 仍可覆写", () => {
    // 未知模型 id，但服务端显式声明 supports_vision=true → yes。
    expect(
      imageCapability({
        provider: "yunhou",
        byokModel: "",
        builtinModelId: "custom-yunhou-vision",
        builtinDisplayName: "Custom Vision",
        vision: "auto",
        builtinCatalogModels: [
          {
            id: "custom-yunhou-vision",
            provider: "yunhou",
            default: false,
            supports_vision: true,
          },
        ],
      }).support,
    ).toBe("yes");

    // 跟随默认且服务端声明 default 条目 supports_vision=false → no（压过 LiteLLM 表）。
    expect(
      imageCapability({
        provider: "yunhou",
        byokModel: "",
        builtinModelId: "",
        builtinDisplayName: "默认模型",
        vision: "auto",
        builtinCatalogModels: [
          {
            id: "gpt-4o",
            provider: "openai",
            default: true,
            supports_vision: false,
          },
        ],
      }).support,
    ).toBe("no");

    // 用户显式 vision="on" 仍可覆盖服务端 false（逃生舱）。
    expect(
      imageCapability({
        provider: "yunhou",
        byokModel: "",
        builtinModelId: "text-only-builtin",
        builtinDisplayName: "Text Only",
        vision: "on",
        builtinCatalogModels: [
          {
            id: "text-only-builtin",
            provider: "deepseek",
            default: false,
            supports_vision: false,
          },
        ],
      }).support,
    ).toBe("yes");

    // 服务端未下发 supports_vision 时，即使本地 LiteLLM/目录为 false（如 deepseek-v4-pro / deepseek-chat），
    // 内置模型也不硬拦截（返回 unknown 放行，避免无手动覆盖项导致的永久锁死）。
    expect(litellmVisionLookup("deepseek-v4-pro")).toBe("no");
    expect(
      imageCapability({
        provider: "yunhou",
        byokModel: "",
        builtinModelId: "",
        builtinDisplayName: "默认模型",
        vision: "auto",
        builtinCatalogModels: [
          {
            id: "deepseek-v4-pro",
            provider: "deepseek",
            default: true,
          },
        ],
      }).support,
    ).toBe("unknown");
    expect(
      imageCapability({
        provider: "yunhou",
        byokModel: "",
        builtinModelId: "deepseek-v4-pro",
        builtinDisplayName: "DeepSeek V4 Pro",
        vision: "auto",
        builtinCatalogModels: [
          {
            id: "deepseek-v4-pro",
            provider: "deepseek",
            default: false,
          },
        ],
      }).support,
    ).toBe("unknown");
    // 服务端未下发 supports_vision 但本地确认为 true（如 gpt-4o）时，仍可正向确认 yes。
    expect(
      imageCapability({
        provider: "yunhou",
        byokModel: "",
        builtinModelId: "",
        builtinDisplayName: "默认模型",
        vision: "auto",
        builtinCatalogModels: [
          {
            id: "gpt-4o",
            provider: "openai",
            default: true,
          },
        ],
      }).support,
    ).toBe("yes");
  });

  it("modelLabel:display_name 优先;空串回退 id;两者皆空回退空串(展示文案是调用方职责)", () => {
    expect(
      imageCapability({
        provider: "yunhou",
        byokModel: "",
        builtinModelId: "deepseek-v4-flash",
        builtinDisplayName: "DeepSeek V4 Flash",
        vision: "auto",
      }).modelLabel,
    ).toBe("DeepSeek V4 Flash");
    // display_name 空串(目录未拉到)回退 id(selectionDisplayName 先例)。
    expect(
      imageCapability({
        provider: "yunhou",
        byokModel: "",
        builtinModelId: "deepseek-v4-flash",
        builtinDisplayName: "",
        vision: "auto",
      }).modelLabel,
    ).toBe("deepseek-v4-flash");
    // 2026-10-03 复审修复:不再硬编码中文「默认」—— 纯 lib 无 i18n 职责,
    // 「跟随默认」的展示名由调用方传(Composer 传 imagesDefaultModel 文案)。
    expect(
      imageCapability({
        provider: "yunhou",
        byokModel: "",
        builtinModelId: "",
        builtinDisplayName: "",
        vision: "auto",
      }).modelLabel,
    ).toBe("");
  });
});

describe("imageCapability(用户三态声明优先于查表)", () => {
  it('vision="on" 恒 yes:表里 false 的也被解开(逃生舱)', () => {
    // deepseek-v4-pro 在 LiteLLM 快照里全 provider 一致 false;
    // 用户显式声明支持时声明压表(表滞后/表错的兜底,修订核心)。
    expect(litellmVisionLookup("deepseek-v4-pro")).toBe("no");
    expect(byok("deepseek-v4-pro", "on").support).toBe("yes");
  });

  it('vision="off" 恒 no:表里 true 的也被压住', () => {
    expect(litellmVisionLookup("gpt-4o")).toBe("yes");
    expect(byok("gpt-4o", "off").support).toBe("no");
    // off 也是「该模型不支持」而不是内置门禁(builtinBlocked 恒 false)。
    expect(byok("gpt-4o", "off").builtinBlocked).toBe(false);
  });

  it('vision="on" 对空模型名也恒 yes(声明不看表)', () => {
    expect(byok("", "on").support).toBe("yes");
  });
});

describe("imageCapability(auto:查 LiteLLM 蒸馏快照,精确匹配)", () => {
  it.each(["gpt-4o", "gemini-2.5-pro", "claude-sonnet-4-6", "deepseek-v4.1-flash"])(
    "快照 supports_vision=true 的 %s → yes",
    (model) => {
      expect(byok(model).support).toBe("yes");
    },
  );

  it.each(["deepseek-v4-pro", "deepseek-chat", "o1-mini", "qwen3-32b"])(
    "快照 supports_vision=false 的 %s → no",
    (model) => {
      expect(byok(model).support).toBe("no");
    },
  );

  it.each(["my-fine-tune", "acme-frobnicator-9000", ""])(
    "查不到 [%s] → unknown(warn-but-allow,不猜 no)",
    (model) => {
      expect(byok(model).support).toBe("unknown");
    },
  );

  it("BYOK 的 builtinBlocked 恒 false(即使 support = no)", () => {
    expect(byok("deepseek-v4-pro").builtinBlocked).toBe(false);
    expect(byok("gpt-4o").builtinBlocked).toBe(false);
    expect(byok("").builtinBlocked).toBe(false);
  });

  it("BYOK modelLabel = model id 原样", () => {
    expect(byok("gpt-4o").modelLabel).toBe("gpt-4o");
    expect(byok("openai/gpt-4o-2024-08-06").modelLabel).toBe(
      "openai/gpt-4o-2024-08-06",
    );
  });
});

describe("litellmVisionLookup(归一化口径,与蒸馏侧一致)", () => {
  it("trim + 小写", () => {
    expect(litellmVisionLookup("  GPT-4O  ")).toBe("yes");
    expect(litellmVisionLookup("DEEPSEEK-V4-PRO")).toBe("no");
  });

  it('含 "/" 时先试全 id、再试最后一个 "/" 后的片段', () => {
    // 全 id 不是快照 key(快照 key 已是尾段归一);尾段命中。
    expect(litellmVisionLookup("openai/gpt-4o")).toBe("yes");
    expect(litellmVisionLookup("azure_ai/deepseek-v4-pro")).toBe("no");
    // 尾段也查不到 → unknown(不做子串匹配:"gpt-4o-fake" 不吃 "gpt-4o")。
    expect(litellmVisionLookup("openai/gpt-4o-fake")).toBe("unknown");
  });

  it("空串 → unknown", () => {
    expect(litellmVisionLookup("")).toBe("unknown");
    expect(litellmVisionLookup("   ")).toBe("unknown");
  });
});

// 2026-10-24 匹配收敛:auto 的判定顺序 = 目录蒸馏(models.dev
// `modalities.input`)→ LiteLLM 快照 → unknown;**与 Rust
// `litellm_vision::vision_effective_with_catalog` 同一顺序**。
const CATALOG: CatalogProvider[] = [
  {
    id: "acme",
    name: "Acme",
    family: "openai",
    api: "https://api.acme.example/v1",
    endpoints: { openai: { base_url: "https://api.acme.example/v1" } },
    models: [
      { id: "gpt-4o", input_modalities: ["text"] },
      { id: "acme-vision", input_modalities: ["text", "image"] },
      { id: "acme-text", input_modalities: ["text"] },
      { id: "acme-plain" },
    ],
    auth_kinds: ["api_key"],
    hidden: false,
  },
];

describe("catalogVisionLookup(目录蒸馏优先)", () => {
  const lookup = (model: string, presetId: string | null = "acme") =>
    catalogVisionLookup(model, { presetId, catalog: CATALOG });

  it("目录声明含 image → yes;只有 text → no;未声明模态 → unknown", () => {
    expect(lookup("acme-vision")).toBe("yes");
    expect(lookup("acme-text")).toBe("no");
    expect(lookup("acme-plain")).toBe("unknown");
  });

  it("preset 未命中时按端点同源反查;未知供应商 → unknown", () => {
    expect(
      catalogVisionLookup("acme-vision", {
        presetId: "no-such-preset",
        baseUrls: ["https://api.acme.example/v1"],
        catalog: CATALOG,
      }),
    ).toBe("yes");
    expect(
      catalogVisionLookup("acme-vision", {
        presetId: "no-such-preset",
        baseUrls: ["https://other.example/v1"],
        catalog: CATALOG,
      }),
    ).toBe("unknown");
  });

  it("模型 id 归一化与 Rust 同口径(vendor/ 前缀、:variant、[1m] 标记)", () => {
    expect(lookup("vendor/acme-vision")).toBe("yes");
    expect(lookup("acme-vision:free")).toBe("yes");
    expect(lookup("acme-vision[1m]")).toBe("yes");
  });

  it("归一化回落要求同 vendor;精确行无模态也不得跨 vendor 借用", () => {
    const models = [
      { id: "a/shared" },
      { id: "b/shared", input_modalities: ["text", "image"] },
    ];
    expect(catalogVisionLookup("a/shared", { presetId: "acme", catalog: [{ ...CATALOG[0]!, models }] })).toBe(
      "unknown",
    );

    const sameVendor = [
      { id: "a/shared" },
      { id: "a/shared:pro", input_modalities: ["text", "image"] },
      { id: "b/shared", input_modalities: ["text"] },
    ];
    expect(
      catalogVisionLookup("a/shared", { presetId: "acme", catalog: [{ ...CATALOG[0]!, models: sameVendor }] }),
    ).toBe("yes");
  });

  it("端点反查要求完整归一化 base_url 相同,不能只看 origin", () => {
    expect(
      catalogVisionLookup("acme-vision", {
        baseUrls: ["https://api.acme.example/custom"],
        catalog: CATALOG,
      }),
    ).toBe("unknown");
    expect(
      catalogVisionLookup("acme-vision", {
        baseUrls: [" HTTPS://API.ACME.EXAMPLE:443/v1/ "],
        catalog: CATALOG,
      }),
    ).toBe("yes");

    const httpCatalog = [{ ...CATALOG[0]!, api: "http://api.acme.example/v1", endpoints: {} }];
    expect(
      catalogVisionLookup("acme-vision", {
        baseUrls: ["http://API.ACME.EXAMPLE:80/v1"],
        catalog: httpCatalog,
      }),
    ).toBe("yes");
    expect(
      catalogVisionLookup("acme-vision", {
        baseUrls: ["https://api.acme.example:444/v1"],
        catalog: CATALOG,
      }),
    ).toBe("unknown");
  });

  it("端点反查包含目录顶层 api,并按 chat → openai → anthropic 选择调用方证据", () => {
    const apiOnly = {
      ...CATALOG[0]!,
      endpoints: {},
    };
    expect(
      catalogVisionLookup("acme-vision", {
        baseUrls: ["https://api.acme.example/v1"],
        catalog: [apiOnly],
      }),
    ).toBe("yes");

    const textProvider = {
      ...CATALOG[0]!,
      id: "text-provider",
      endpoints: { chat: { base_url: "https://shared.example/chat" } },
      models: [{ id: "acme-vision", input_modalities: ["text"] }],
    };
    const imageProvider = {
      ...CATALOG[0]!,
      id: "image-provider",
      endpoints: { openai: { base_url: "https://shared.example/openai" } },
    };
    expect(
      catalogVisionLookup("acme-vision", {
        baseUrls: [textProvider.endpoints.chat.base_url, imageProvider.endpoints.openai.base_url],
        catalog: [imageProvider, textProvider],
      }),
    ).toBe("no");
  });
});

describe("imageCapability(目录优先于 LiteLLM)", () => {
  const provider = {
    id: "p_aaaa0001",
    name: "Acme",
    preset_id: "acme",
    models: [],
  } as unknown as Parameters<typeof imageCapability>[0]["libraryProvider"];

  const cap = (model: string, vision: "auto" | "on" | "off", withProvider = true) =>
    imageCapability({
      provider: "openai-compatible",
      byokModel: model,
      builtinModelId: "",
      builtinDisplayName: "",
      vision,
      libraryProvider: withProvider ? provider : undefined,
    }).support;

  it("auto:目录说 no → no(即使 LiteLLM 说 yes)", () => {
    __setProviderCatalogCacheForTests(CATALOG);
    expect(cap("gpt-4o", "auto")).toBe("no");
  });

  it("auto:目录说 yes → yes(LiteLLM 查不到也生效)", () => {
    __setProviderCatalogCacheForTests(CATALOG);
    expect(cap("acme-vision", "auto")).toBe("yes");
  });

  it("auto:目录未知 → 退回 LiteLLM;显式 on/off 仍压过两者", () => {
    __setProviderCatalogCacheForTests(CATALOG);
    expect(cap("acme-plain", "auto")).toBe("unknown");
    __setProviderCatalogCacheForTests([]);
    expect(cap("gpt-4o", "auto")).toBe("yes");
    __setProviderCatalogCacheForTests(CATALOG);
    expect(cap("gpt-4o", "on")).toBe("yes");
    expect(cap("acme-vision", "off")).toBe("no");
    // 无库供应商(老调用形态)→ 只查 LiteLLM,行为与旧版逐字相同。
    __resetProviderCatalogCacheForTests();
    expect(cap("gpt-4o", "auto", false)).toBe("yes");
  });
});
