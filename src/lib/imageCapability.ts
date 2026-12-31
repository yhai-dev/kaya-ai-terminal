// src/lib/imageCapability.ts
//
// 模型看图(vision)能力判定(2026-10-02 粘贴图片 P1 初版;2026-10-03
// 设计修订,spec docs/superpowers/specs/2026-10-02-chat-image-paste-design.md
// §2.3 能力闸的 2026-10-03 修订段)。
//
// 纯函数模块:参数现取现传,不订阅 store(测试友好;调用方传快照)。
//
// 判定分三层：
// 1. 用户声明优先：活动模型条目的 vision 三态（auto/on/off）—— on 恒 yes、off 恒 no，
//    均不看表。
// 2. auto = 先查 models.dev 蒸馏的供应商目录 input_modalities；目录未知才查 LiteLLM 快照
//    （src/lib/data/litellmVision.json）。内置链路按当前选中的内置模型（或目录 default 条目）
//    复用同一条判定链，不再硬阻断（builtinBlocked 恒 false）。
// 3. 两侧都精确匹配，不做子串猜测；仍无结论 → unknown（warn-but-allow，不猜 no）。

import litellmVision from "./data/litellmVision.json";
import type { ModelProvider, VisionKind } from "./modelLibrary";
import { cachedProviderCatalog } from "./providerCatalog";
import type { CatalogModel, CatalogProvider } from "./providerCatalog";

export type ImageSupport = "yes" | "no" | "unknown";

export interface ImageCapability {
  support: ImageSupport;
  /** 当前模型展示名。内置链路:调用方解析后的 display_name → 内置
   *  model id → 空串(「跟随默认」的展示文案是 i18n 职责,纯 lib 不埋
   *  硬编码中文,由调用方传 `t("composer.imagesDefaultModel")`);
   *  BYOK:model id 原样。 */
  modelLabel: string;
  /** 已移除内置硬阻断；保留字段以兼容旧调用方，恒 false。 */
  builtinBlocked: boolean;
}

/** LiteLLM 蒸馏快照(models:归一 id → supports_vision)。 */
const VISION_TABLE: Record<string, boolean> = (
  litellmVision as { models: Record<string, boolean> }
).models;

/**
 * 查 LiteLLM 快照:用户模型 id 归一化(trim + 小写;含 "/" 时额外试
 * 最后一个 "/" 后的片段,与蒸馏侧的 key 归一化同口径)**精确**匹配。
 * 有值 → "yes"/"no";查不到 → "unknown"。不做子串匹配(真实数据表,
 * 子串猜正是被否决的设计)。
 *
 * 独立导出:目录未收录时作为 auto 判定的第二证据源(ProviderDetail 的
 * 视觉说明 / 详情页图片能力同一条解析链)。
 */
export function litellmVisionLookup(model: string): ImageSupport {
  const id = model.trim().toLowerCase();
  if (!id) return "unknown";
  const hit = VISION_TABLE[id];
  if (hit !== undefined) return hit ? "yes" : "no";
  const idx = id.lastIndexOf("/");
  if (idx !== -1) {
    const seg = id.slice(idx + 1);
    const segHit = VISION_TABLE[seg];
    if (segHit !== undefined) return segHit ? "yes" : "no";
  }
  return "unknown";
}

/** 纯函数,参数现取,不订阅 store(测试友好;调用方传快照)。
 *  builtinDisplayName 必传(2026-10-03 复审修复:此前可空 + 硬编码中文
 *  「默认」回退 —— 纯 lib 不埋 i18n 文案;「跟随默认」/ 目录缺失的展示
 *  名由调用方负责解析,如 Composer 传
 *  `selectionDisplayName(...) ?? t("composer.imagesDefaultModel")`)。
 *  vision 必传(2026-10-03 设计修订):活动模型库条目的三态声明,
 *  调用方缺值时按 "auto"。 */
export function imageCapability(args: {
  provider: string; // state.llm.provider
  byokModel: string; // state.llm.model
  builtinModelId: string; // state.builtinChatModel
  builtinDisplayName: string; // 调用方解析后的展示名(空串 = 回退 model id)
  vision: VisionKind; // 活动模型库条目的图片输入声明(缺省 "auto")
  /** 活动模型所属的库供应商（目录反查用）；缺省 = 只查 LiteLLM 快照。 */
  libraryProvider?: ModelProvider;
  /** 内置模型目录快照（provider="yunhou" 时用于跟随默认定位实际模型及消费服务端视觉能力声明）。 */
  builtinCatalogModels?: ReadonlyArray<{
    id: string;
    provider?: string;
    default?: boolean;
    supports_vision?: boolean;
  }>;
}): ImageCapability {
  const {
    provider,
    byokModel,
    builtinModelId,
    builtinDisplayName,
    vision,
    libraryProvider,
    builtinCatalogModels,
  } = args;
  if (provider === "yunhou") {
    const trimmedBuiltin = builtinModelId.trim();
    const selectedEntry = trimmedBuiltin
      ? builtinCatalogModels?.find((m) => m.id === trimmedBuiltin)
      : builtinCatalogModels?.find((m) => m.default);
    const effectiveModelId = trimmedBuiltin || selectedEntry?.id || "";
    const fromServer: ImageSupport =
      typeof selectedEntry?.supports_vision === "boolean"
        ? selectedEntry.supports_vision
          ? "yes"
          : "no"
        : "unknown";
    const fromCatalog = selectedEntry?.provider
      ? catalogVisionLookup(effectiveModelId, { presetId: selectedEntry.provider })
      : "unknown";
    // 内置模型没有设置页手动「开启看图」覆盖项，且实际路由由 Yunhou 网关动态决定：
    // 服务端未显式下发 supports_vision=false 时，本地静态目录/LiteLLM 仅用于正向确认 yes，
    // 不把未知/滞后条目误判为 no 硬拦截，改为 unknown 警告放行并由服务端兜底。
    const local = catalogFallback(fromCatalog, litellmVisionLookup(effectiveModelId));
    const support: ImageSupport =
      vision === "on"
        ? "yes"
        : vision === "off"
          ? "no"
          : fromServer !== "unknown"
            ? fromServer
            : local === "yes"
              ? "yes"
              : "unknown";
    return {
      support,
      modelLabel: builtinDisplayName || builtinModelId,
      builtinBlocked: false,
    };
  }
  // 用户声明优先:on/off 不看表(表里没有 / 表错了由声明兜底);
  // auto = **目录蒸馏优先**(models.dev modalities.input),再退 LiteLLM
  // 快照(2026-10-24 匹配收敛:与 Rust `vision_effective_with_catalog`
  // 同一顺序 —— 两侧判定顺序不一致会让界面提示与实际投影相反)。
  const support: ImageSupport = effectiveVisionSupport(
    byokModel,
    vision,
    libraryProvider,
  );
  return { support, modelLabel: byokModel, builtinBlocked: false };
}

/**
 * 有效视觉链的**单一实现**(2026-10-24 review 阻塞修复):显式 on/off →
 * 目录模态 → LiteLLM 快照 → 未知。Rust `vision_effective_with_catalog` 的
 * TS 镜像。
 *
 * Composer 的图片闸与设置页 / 网关目录的视觉徽标必须走同一条链 —— 此前
 * `mergeGatewayCatalog` 自己拼兜底(只看目录 + 「未知不算否」),于是同一
 * 模型在三处出现三种结论:显式 on 被目录的 text 覆盖、显式 off 被目录的
 * image 覆盖、目录未知时不查 LiteLLM(徽标随网关启停翻转)。
 *
 * 注意「未知」的**终局由消费方决定**,不要试图统一:Composer 的发送闸把
 * unknown 当「警告放行」(不拦用户发图),网关目录徽标是布尔、按 Rust
 * `vision_effective_with_catalog` 的 fail-safe 折成 false。本函数只负责
 * 给出三态,不替消费方拍终局。
 */
export function effectiveVisionSupport(
  model: string,
  vision: VisionKind,
  provider?: ModelProvider,
  context?: CatalogProvider | null,
): ImageSupport {
  if (vision === "on") return "yes";
  if (vision === "off") return "no";
  return catalogFallback(
    context !== undefined ? catalogVisionLookup(model, { context }) : catalogVisionFromProvider(provider, model),
    litellmVisionLookup(model),
  );
}

/** 目录未知时退回第二证据源(未知不吞掉后面的判断)。 */
function catalogFallback(fromCatalog: ImageSupport, fromLitellm: ImageSupport): ImageSupport {
  return fromCatalog === "unknown" ? fromLitellm : fromCatalog;
}

/**
 * 模型 id 归一化(2026-10-24)—— Rust `catalog::normalize_model_id` 的
 * TS 镜像:trim + 小写 + 剥 `vendor/` 前缀(取最后一段)+ 剥 `[...]`
 * 形态标记 + 剥 `:variant` 后缀。**两侧口径必须一致**,否则同一模型在
 * 目录里命中、在 Rust 侧查不到(或反之)。
 */
export function normalizeCatalogModelId(raw: string): string {
  let s = raw.trim().toLowerCase();
  const slash = s.lastIndexOf("/");
  if (slash !== -1) s = s.slice(slash + 1);
  s = stripBrackets(s);
  const colon = s.lastIndexOf(":");
  if (colon !== -1) s = s.slice(0, colon);
  return s.trim();
}

/** Rust `catalog::model_vendor` 的 TS 镜像,只用于归一化回落的同 vendor 闸。 */
function catalogModelVendor(raw: string): string | undefined {
  const s = raw.trim().toLowerCase();
  const slash = s.lastIndexOf("/");
  if (slash === -1) return undefined;
  return s.slice(0, slash).trim() || undefined;
}

function stripBrackets(s: string): string {
  let out = "";
  let depth = 0;
  for (const ch of s) {
    if (ch === "[") depth += 1;
    else if (ch === "]") depth = Math.max(0, depth - 1);
    else if (depth === 0) out += ch;
  }
  return out;
}

/** base_url 归一化—— Rust `catalog::normalize_base_url` 的 TS 镜像:
 * trim、去尾斜杠、scheme / host 小写,path 保留大小写并参与精确比较。 */
function normalizeCatalogBaseUrl(raw: string): string {
  const trimmed = raw.trim().replace(/\/+$/, "");
  try {
    const url = new URL(trimmed);
    return `${url.protocol.toLowerCase()}//${url.host.toLowerCase()}${url.pathname.replace(/\/+$/, "")}`;
  } catch {
    return trimmed;
  }
}

/** 目录条目反查:preset_id 优先,完整归一化 base_url 兜底(与 Rust
 *  `catalog::match_by_base_url` 同口径,包含顶层 api)。 */
export function catalogProviderFor(
  catalog: CatalogProvider[],
  presetId: string | null | undefined,
  baseUrls: Array<string | null | undefined>,
): CatalogProvider | undefined {
  if (presetId) {
    const hit = catalog.find((p) => p.id === presetId);
    if (hit) return hit;
  }
  for (const url of baseUrls) {
    if (!url) continue;
    const needle = normalizeCatalogBaseUrl(url);
    if (!needle) continue;
    for (const p of catalog) {
      const candidates = [
        p.api,
        p.endpoints.chat?.base_url,
        p.endpoints.anthropic?.base_url,
        p.endpoints.openai?.base_url,
      ];
      if (candidates.some((candidate) => candidate?.trim() && normalizeCatalogBaseUrl(candidate) === needle)) {
        return p;
      }
    }
  }
  return undefined;
}

/** 目录蒸馏的视觉能力(2026-10-24):models.dev `modalities.input` 含
 *  image → yes;有条目但未声明模态 → unknown(未知 ≠ 不支持);目录未载
 *  / 反查不到 → unknown。
 *
 *  `json` 参数让调用方传供应商身份(preset_id 或端点 base_urls);
 *  `ProviderDetail` 用草稿值直接调,`imageCapability` 用库供应商调。 */
export function catalogVisionLookup(
  model: string,
  args: {
    presetId?: string | null;
    baseUrls?: Array<string | null | undefined>;
    /** 已载入的目录快照(缺省读模块缓存;测试可显式传)。 */
    catalog?: CatalogProvider[] | null;
    context?: CatalogProvider | null;
  } = {},
): ImageSupport {
  const catalog = args.catalog ?? cachedProviderCatalog();
  const entry = args.context !== undefined ? args.context
    : catalogProviderFor(catalog ?? [], args.presetId, args.baseUrls ?? []);
  if (!entry) return "unknown";
  const norm = normalizeCatalogModelId(model);
  if (!norm) return "unknown";
  const pick = (m: CatalogModel): string[] | undefined =>
    m.input_modalities && m.input_modalities.length > 0 ? m.input_modalities : undefined;
  // 精确 id 命中且该行有模态 → 用它;否则取第一条有模态的同 vendor 同族行
  // (与 Rust `lookup_model_value` 同一条实现;一侧无前缀时维持兼容)。
  const exact = entry.models.find((m) => m.id.trim() === model.trim());
  const queryVendor = catalogModelVendor(model);
  const row =
    (exact && pick(exact) ? exact : undefined) ??
    entry.models.find((m) => {
      if (pick(m) === undefined || normalizeCatalogModelId(m.id) !== norm) return false;
      const candidateVendor = catalogModelVendor(m.id);
      return queryVendor === undefined || candidateVendor === undefined || queryVendor === candidateVendor;
    });
  const modalities = row ? pick(row) : undefined;
  if (!modalities) return "unknown";
  return modalities.includes("image") ? "yes" : "no";
}

/** 库供应商 → 目录反查(组装 preset_id 与端点 base_url)。 */
export function catalogVisionFromProvider(
  provider: ModelProvider | undefined,
  model: string,
): ImageSupport {
  if (!provider) return "unknown";
  return catalogVisionLookup(model, {
    presetId: provider.preset_id ?? null,
    baseUrls: [provider.chat?.base_url, provider.openai?.base_url, provider.anthropic?.base_url],
  });
}

/** 从 store 镜像解析 active 模型所属的库供应商(activeModelId 形如
 *  `<provider_id>:<model_id>`,provider id 是 `p_`+8hex)。 */
export function providerOfActiveModel(
  providers: ModelProvider[],
  activeModelId: string,
): ModelProvider | undefined {
  const m = /^(p_[0-9a-f]{8}):/.exec(activeModelId);
  if (!m) return undefined;
  return providers.find((p) => p.id === m[1]);
}

/** 每 provider 解析一次,模型行共享同一目录身份。 */
export function providerCatalogContext(provider?: ModelProvider): CatalogProvider | null {
  return provider ? catalogProviderFor(cachedProviderCatalog() ?? [], provider.preset_id,
    [provider.chat?.base_url, provider.openai?.base_url, provider.anthropic?.base_url]) ?? null : null;
}
/** 模型值查找沿用视觉链的 exact / normalized / vendor 口径。 */
export function catalogThinkingEfforts(context: CatalogProvider | null, model: string): string[] {
  const pick = (m: CatalogModel) => m.thinking_efforts?.length ? m.thinking_efforts : undefined;
  const exact = context?.models.find((m) => m.id.trim() === model.trim());
  if (exact && pick(exact)) return pick(exact)!;
  const vendor = catalogModelVendor(model);
  return context?.models.find((m) => pick(m) && normalizeCatalogModelId(m.id) === normalizeCatalogModelId(model)
    && (!vendor || !catalogModelVendor(m.id) || vendor === catalogModelVendor(m.id)))?.thinking_efforts ?? [];
}
