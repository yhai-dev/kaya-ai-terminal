// 供应商分层 Task 12(2026-10-16)—— SettingsModels 详情编辑器的**草稿
// 模型与纯函数**。草稿形状直接对齐 v2 库模型(端点不带 model,模型清单
// 独立成行);从 Task 11 过渡编辑器的「三切片各带一个 model 输入框」升级
// 为「端点只管 base_url / enabled(+ chat 附加字段 / openai wire),模型
// 在模型列表区逐行编辑」。
//
// 本模块不碰 store / IPC:providerToDraft / catalogToProvider /
// normalizeProviderDraft / sameProviderDraft 都是纯函数,壳
// (SettingsModels.tsx)负责状态编排与保存副作用。

import { normalizeBaseUrl } from "../../../lib/llm";
import {
  endpointEnabled,
  isChatgptUpstreamProvider,
  visionOf,
  wireOf,
  type ChatEndpoint,
  type ModelProvider,
  type ProviderModel,
  type VisionKind,
  type WireKind,
} from "../../../lib/modelLibrary";
import type { CatalogProvider } from "../../../lib/providerCatalog";

/** 模型行草稿(对应 ProviderModel;enabled / vision 在编辑期恒有值,
 *  保存时按「缺省不落盘」口径收敛)。 */
export interface ModelRowDraft {
  id: string;
  /** 缺省 true(启用);保存时 false 才落成 `enabled: false`。 */
  enabled: boolean;
  /** 三态声明;保存时 "auto" 不落盘(与 Rust serde 缺省同口径)。 */
  vision: VisionKind;
  /** "auto"(目录快照)/ 缺省 = "manual"(不落盘);编辑期透传不修改。 */
  source?: string;
  /** 协议归属;缺省 / 空数组 = 跟随 provider 全部启用端点。本期 UI 无
   *  protocols 编辑控件,既有值原样透传,新增行 undefined。 */
  protocols?: string[];
  /** 模型元数据(2026-10-19 全量目录 Task 1;编辑期透传,可选 —— 本期 UI
   *  无编辑控件,但草稿 → upsert 必须携带,否则保存会把目录 / 在线发现
   *  带回的元数据静默洗掉)。 */
  context_window?: number | null;
  max_output_tokens?: number | null;
  display_name?: string | null;
  /** kimi-code 能力词表子集(spec §7.1;2026-10-20 批次一 Task 1)。
   *  2026-10-24 起详情页可勾选 `video_in` / `audio_in`;`image_in` /
   *  `tool_use` 是派生只读(不写词表,由投影侧按视觉 / 恒定规则追加)。 */
  capabilities?: string[];
  /** 2026-10-22:模型行「思考」的**显式声明**(复选框勾选 / 取消勾选写
   *  的就是这个字段)。`false` 也必须透传 —— 显式否定压过目录蒸馏,
   *  取消勾选才真的关得掉。保存时落盘。 */
  thinking?: boolean;
  /** 2026-10-22:模型行「思考」的**有效值**(Rust 算好的,复选框勾选态
   *  的唯一数据源)。**计算字段**:编辑期只读透传,保存时**不回写**
   *  (回写会被 Rust 写盘漏斗清掉 —— 别制造无谓往返)。 */
  effective_thinking?: boolean;
  /** 2026-10-24:**用户显式声明**的思考档位(词表由 Rust 校验 + 定序);
   *  空数组 = 未声明(回退目录 `reasoning_options`)。 */
  thinking_efforts?: string[];
  /** 2026-10-24:默认思考档位,必须落在 `thinking_efforts` 内。 */
  thinking_default?: string | null;
  /** 2026-10-24:有效档位(**计算字段**:显式 → 目录蒸馏;思考能力无效时
   *  为空)。编辑期只读,保存时**不回写**。 */
  effective_thinking_efforts?: string[];
  /** 2026-11-21(Responses→Chat):模型行「Responses 经 Chat 转发」显式偏好。
   *  勾选写 `true`;取消勾选 = 清除(摘键,回到缺省「原生优先」)。
   *  与 Rust 同口径:**只有 `true` 落盘**(未配置 ≡ false),保存侧归一化
   *  只透传显式 true,不送 false。 */
  responses_via_chat?: boolean;
}

/** chat 切片草稿(v2:不带 model;附加字段是 provider 级默认)。 */
export interface ChatSliceDraft {
  base_url: string;
  reasoning_model: string | null;
  thinking: "auto" | "on" | "off";
  max_context_messages: number | null;
  enabled?: boolean;
}

/** anthropic / openai 切片草稿(wire 仅 openai 有意义)。 */
export interface EndpointSliceDraft {
  base_url: string;
  wire?: WireKind;
  enabled?: boolean;
}

/** 供应商详情编辑器草稿。apiKey 不进库文件,keychain
 *  (`llm_api_key_<p_id>`)的编辑期副本;`preset_id` 由目录选择器定格。
 *  2026-10-17(Phase 3 Task 4):`authKind` 进草稿 —— 库值 `"oauth"` 映射
 *  为 oauth,None / `"api_key"` 映射为 api_key。**回传纪律**(裁决 3):
 *  只有用户显式切换(dirty 标记,壳侧 `authKindDirtyRef`)才把 auth_kind
 *  写进 upsert payload;未脏必须省略(Rust 三态 None = 保留,否则会把既存
 *  oauth 洗成 api_key)。 */
export interface ProviderDraft {
  /** "builtin" = 内置条目(不进库);库 provider id(p_…)/ 未上推旧
   *  profile 的 m_ 占位 id;新增 = 预铸的 p_ id。 */
  id: string;
  name: string;
  apiKey: string;
  /** "api_key" | "oauth"(默认 api_key;切换不碰 token —— 退出登录是
   *  独立动作,见 ProviderDetail 的 OAuth 卡)。 */
  authKind: "api_key" | "oauth";
  /** 目录预设来源(选中 PresetPicker 条目时定格);手改端点不摘除。 */
  preset_id?: string | null;
  /** 旧单 key 回落资格(沿用 store.ModelProfile.legacyKeyFallback)。 */
  legacyKeyFallback?: boolean;
  chat: ChatSliceDraft | null;
  anthropic: EndpointSliceDraft | null;
  openai: EndpointSliceDraft | null;
  models: ModelRowDraft[];
  /** provider 级自定义出站头(spec 2026-10-20 §4.2;2026-10-20 批次一
   *  Task 1)。本期 UI 无编辑控件,既有值原样透传,新增 provider 时为空。
   *  值支持 `$KAYA_SESSION_FINGERPRINT` 动态哨兵,网关注入期求值。 */
  extraHeaders?: Array<{ name: string; value: string }>;
}

/** chat 切片默认值(新增 provider / 启用 chat 切片时用)。 */
export const DEFAULT_CHAT_SLICE: ChatSliceDraft = {
  base_url: "",
  reasoning_model: null,
  thinking: "off",
  max_context_messages: 50,
};

export const clampContextMessages = (v: number | null | undefined) =>
  Math.min(200, Math.max(4, Number(v) || 50));

/** 「思考」类能力词条(kimi 词表子集)—— 与 Rust `is_thinking_capability`
 *  同口径(两侧必须一致:前端摘不掉的词条,Rust 仍会认成思考来源)。 */
export const THINKING_CAPABILITY_WORDS = ["thinking", "always_thinking"] as const;

/** 能力词条是否属于「思考」类。 */
export function isThinkingCapability(capability: string): boolean {
  return THINKING_CAPABILITY_WORDS.some((w) => w === capability);
}

/** 思考档位词表(2026-10-24)—— 与 Rust
 *  `model_library::THINKING_EFFORT_WORDS` **同序同集合**(由弱到强)。
 *  入库前 Rust 会再按同一张表归一 + 校验,前端只用于渲染与本地定序。 */
export const THINKING_EFFORT_WORDS = [
  "minimal",
  "low",
  "medium",
  "high",
  "xhigh",
  "max",
  "ultra",
] as const;

/** kimi-code 能力词表全集(2026-10-24,与 Rust `KIMI_CAPABILITY_WORDS`
 *  同集合)—— 写库前的本地定序,避免同输入不同顺序造成草稿判脏。 */
export const KIMI_CAPABILITY_ORDER = [
  "thinking",
  "always_thinking",
  "image_in",
  "video_in",
  "audio_in",
  "tool_use",
] as const;

/** 按词表定序(未知词条排在最后并保持原序;空数组原样返回)。 */
export function orderCapabilities(words: Iterable<string>): string[] {
  const set = new Set(words);
  const ordered: string[] = KIMI_CAPABILITY_ORDER.filter((w) => set.has(w));
  for (const w of set) if (!ordered.includes(w)) ordered.push(w);
  return ordered;
}

/** 按 [`THINKING_EFFORT_WORDS`] 定序 + 去重。 */
export function orderEfforts(words: Iterable<string>): string[] {
  const set = new Set(words);
  return THINKING_EFFORT_WORDS.filter((w) => set.has(w));
}

/**
 * 摘掉 `capabilities` 里的思考词条(thinking / always_thinking)——
 * 「清除声明」的第二步(2026-10-22)。
 *
 * 为什么必须单独摘:`capabilities` 是「显式声明」之外的**另一路**思考
 * 来源 —— preset 实例化 / 在线发现会把目录 `reasoning=true` 投影成
 * `capabilities: ["thinking"]`,旧版本用户手勾的旧复选框也写它。Rust
 * 侧的有效值优先级链是「显式声明 > capabilities > 目录蒸馏」:只摘
 * `thinking` 键的话,有效值仍由 capabilities 决定 = true,复选框立刻又
 * 显示勾选 —— 「清除声明」看起来毫无反应。
 *
 * 摘掉它与「按目录自动判断」等价(那个词条本身就是目录 reasoning 的
 * 投影);对旧版本手勾出来的词条,摘掉 = 用户主动清除了自己的声明。
 * 其它词条(image_in / tool_use / video_in / audio_in …)保持不动。
 *
 * 返回 `undefined` = 摘掉整个键(空数组不落盘,与 Rust serde skip 同口径)。
 */
export function stripThinkingCapabilities(
  capabilities: string[] | undefined,
): string[] | undefined {
  if (!capabilities || capabilities.length === 0) return undefined;
  const kept = capabilities.filter((c) => !isThinkingCapability(c));
  return kept.length > 0 ? kept : undefined;
}

/** 手工录入模型名的归一化:trim + 小写(MiniMax / SiliconFlow 官方 id
 *  大小写敏感,按 baseUrl 例外保留;沿用 Task 11 前编辑器的口径,前端是
 *  唯一归一化点,Rust 不二次改写)。
 *  只作用于「手工录入」的模型名(chat 切片 reasoning_model 与
 *  source ≠ "auto" 的模型行);目录预填(source === "auto")的模型 id
 *  以目录为权威,逐字节保留(仅 trim),见 normalizeProviderDraft。 */
export function chatModelCase(normalizedBaseUrl: string, model: string): string {
  const preserve = /minimax|siliconflow/i.test(normalizedBaseUrl);
  const trimmed = model.trim();
  return preserve ? trimmed : trimmed.toLowerCase();
}

/** draft 的数组形态 `extraHeaders` → wire 的 Record 形态 `extra_headers`
 *  (2026-10-20 批次一 Task 1)。空数组 / undefined 统一空对象(Rust 侧
 *  `BTreeMap::is_empty` skip 序列化)。trim 与去重只在落库侧由 Rust
 *  normalize_extra_headers 兜底,前端不做语义校验(本期 UI 无控件)。 */
function extraHeadersToRecord(
  entries: Array<{ name: string; value: string }> | undefined,
): Record<string, string> {
  if (!entries || entries.length === 0) return {};
  const out: Record<string, string> = {};
  for (const { name, value } of entries) {
    const n = name.trim();
    if (!n) continue;
    out[n] = value;
  }
  return out;
}

/** v2 provider → 草稿(模型行 enabled / vision 展开成显式值,保存时回收)。 */
export function providerToDraft(p: ModelProvider): Omit<ProviderDraft, "apiKey"> {
  const toRow = (m: ProviderModel): ModelRowDraft => ({
    id: m.id,
    enabled: m.enabled !== false,
    vision: visionOf(m),
    ...(m.source ? { source: m.source } : {}),
    ...(m.protocols && m.protocols.length > 0 ? { protocols: m.protocols } : {}),
    // 模型元数据透传(可选字段,缺省不进草稿;保存侧归一化回收)。
    ...(m.context_window != null ? { context_window: m.context_window } : {}),
    ...(m.max_output_tokens != null ? { max_output_tokens: m.max_output_tokens } : {}),
    ...(m.display_name != null ? { display_name: m.display_name } : {}),
    // capabilities 透传(可选字段,缺省不进草稿;保存侧归一化回收)。
    ...(m.capabilities && m.capabilities.length > 0
      ? { capabilities: m.capabilities }
      : {}),
    // 思考显式声明(2026-10-22):`false` 也要带过来 —— 显式否定压过目录
    // 蒸馏,漏传就把用户的「取消勾选」静默洗回「按目录支持」。
    ...(m.thinking !== undefined ? { thinking: m.thinking } : {}),
    // 思考有效值(计算字段,只读展示):编辑期透传,保存侧**丢弃**。
    ...(m.effective_thinking !== undefined
      ? { effective_thinking: m.effective_thinking }
      : {}),
    // 思考档位(2026-10-24):显式声明透传(空数组缺省不进草稿);
    // 默认档 null 缺省不进草稿;有效档位是计算字段,只读透传。
    ...(m.thinking_efforts && m.thinking_efforts.length > 0
      ? { thinking_efforts: m.thinking_efforts }
      : {}),
    ...(m.thinking_default != null ? { thinking_default: m.thinking_default } : {}),
    ...(m.effective_thinking_efforts && m.effective_thinking_efforts.length > 0
      ? { effective_thinking_efforts: m.effective_thinking_efforts }
      : {}),
    // Responses 经 Chat 转发(2026-11-21):仅显式 true 进草稿(未配置 ≡
    // false;「清除」的语义由缺省不进草稿 + 保存只送 true 表达)。
    ...(m.responses_via_chat === true ? { responses_via_chat: true } : {}),
  });
  return {
    id: p.id,
    name: p.name,
    authKind: p.auth_kind === "oauth" ? "oauth" : "api_key",
    preset_id: p.preset_id ?? null,
    chat: p.chat
      ? {
          base_url: p.chat.base_url,
          reasoning_model: p.chat.reasoning_model,
          thinking: p.chat.thinking,
          max_context_messages: p.chat.max_context_messages,
          ...(p.chat.enabled === false ? { enabled: false } : {}),
        }
      : null,
    anthropic: p.anthropic
      ? {
          base_url: p.anthropic.base_url,
          ...(p.anthropic.enabled === false ? { enabled: false } : {}),
        }
      : null,
    openai: p.openai
      ? {
          base_url: p.openai.base_url,
          ...(p.openai.wire !== undefined ? { wire: wireOf(p.openai) } : {}),
          ...(p.openai.enabled === false ? { enabled: false } : {}),
        }
      : null,
    models: p.models.map(toRow),
    // extraHeaders 透传(2026-10-20 批次一 Task 1):本期 UI 无编辑控件,
    // 既有值原样透传,空数组防漏存(spec §2 设计原则 3 + 与 context_window
    // 同款「保存不得洗掉」语义)。
    ...(p.extra_headers && Object.keys(p.extra_headers).length > 0
      ? {
          extraHeaders: Object.entries(p.extra_headers).map(([name, value]) => ({
            name,
            value,
          })),
        }
      : {}),
  };
}

/**
 * 目录条目 → 新 provider(选中 PresetPicker 即实例化):preset_id 定格、
 * 协议端点按目录预填(chat 切片补齐附加字段默认值)、模型清单从目录快照
 * 预填 `source: "auto"`(catalog vision: true → "on",缺省 → auto 不落盘;
 * catalog thinking: true → capabilities 预填 "thinking",2026-10-22)。
 */
export function catalogToProvider(c: CatalogProvider, id: string): ModelProvider {
  return {
    id,
    name: c.name,
    preset_id: c.id,
    // 2026-10-27:**oauth-only** 目录条目实例化时默认 OAuth(ChatGPT 订阅
    // 只有 OAuth 一条路 —— 默认 api_key 会让用户对着一个空的 API Key 输入框
    // 找不着北)。同时支持两种认证方式的条目(如 Kimi Coding Plan)维持
    // 既有的 api_key 默认,用户可自行切换。
    ...(c.auth_kinds?.includes("oauth") && !c.auth_kinds.includes("api_key")
      ? { auth_kind: "oauth" }
      : {}),
    chat: c.endpoints.chat
      ? {
          base_url: c.endpoints.chat.base_url,
          reasoning_model: null,
          thinking: "off",
          max_context_messages: 50,
        }
      : null,
    anthropic: c.endpoints.anthropic
      ? { base_url: c.endpoints.anthropic.base_url }
      : null,
    openai: c.endpoints.openai
      ? {
          base_url: c.endpoints.openai.base_url,
          ...(c.endpoints.openai.wire ? { wire: c.endpoints.openai.wire } : {}),
        }
      : null,
    models: c.models.map((m) => ({
      id: m.id,
      source: "auto",
      ...(m.vision ? { vision: "on" as const } : {}),
      // 思考能力(2026-10-22):目录 reasoning 蒸馏为 true 的模型预填
      // **capabilities 词表**("thinking")—— **不是 `thinking` 显式声明**
      // (显式声明只由用户勾选 / 取消勾选产生,此处不写,免得把「目录
      // 推断」固化成「用户断言」)。effective_thinking 同步给 true(只读
      // 展示字段):这条行还没进库,Rust 读路径算不出有效值,而复选框
      // 的勾选态以它为准 —— 不同步的话新建条目会显示成「未勾选」。
      ...(m.thinking
        ? { capabilities: ["thinking"], effective_thinking: true }
        : {}),
      // 档位同样只进计算字段:新增 provider 尚未经过 Rust 读路径,UI 仍需
      // 展示目录有效值;显式集合 / 默认档保持未声明,不把目录值冻结成用户值。
      ...(m.thinking_efforts && m.thinking_efforts.length > 0
        ? { effective_thinking_efforts: [...m.thinking_efforts] }
        : {}),
      // 上下文窗口(2026-10-21 上下文窗口修复):目录带的窗口值预填进库
      // —— 落库后 agent 配置写 `max_context_size` 用它(不再恒 256K)。
      // 目录没有该值 → 不落盘(留空 = 回退缺省常量)。< 1K 的目录值(非
      // chat 模型的真实窗口)不预填,与 Rust `context_window_for_model`
      // 的防呆收口同口径(避免草稿短暂显示、保存又被 Rust clamp 抹掉)。
      ...(m.context_window != null && m.context_window >= 1024
        ? { context_window: m.context_window }
        : {}),
      // 输出上限(2026-10-21 review 阻塞修复):同口径预填 —— opencode 的
      // limit.output 是必填键,库里没有值时投影 / 落库都拿不到真实上限,
      // agent 配置只能写保守缺省。0 / 缺失不预填(未知 = 回退缺省)。
      ...(m.max_output_tokens != null && m.max_output_tokens > 0
        ? { max_output_tokens: m.max_output_tokens }
        : {}),
    })),
    // extra_headers:目录预填(spec §4.2 合入规则同 endpoints —— 只在
    // 添加供应商这一刻预填,之后以库为准,用户显式编辑优先);无预填的
    // 目录条目留空(不落盘)。
    extra_headers: { ...(c.extra_headers ?? {}) },
  };
}

/** base_url 语法校验(与 Rust normalize_provider 同口径:http/https +
 *  非空 host;启用切片保存前拒绝,停用切片保留值不验)。 */
function isValidBaseUrl(u: string): boolean {
  try {
    const parsed = new URL(u);
    return (
      (parsed.protocol === "http:" || parsed.protocol === "https:") &&
      parsed.hostname !== ""
    );
  } catch {
    return false;
  }
}

export function draftModelId(draft: ProviderDraft, row: ModelRowDraft): string {
  const base = normalizeBaseUrl(draft.chat?.base_url ?? "") || draft.openai?.base_url.trim() || "";
  return row.source === "auto" ? row.id.trim() : chatModelCase(base, row.id);
}

/**
 * 草稿 → 库 provider(校验 + 归一化)。失败给原因,调用方 toast 后不写盘:
 *   - "incomplete":启用切片 base_url 为空(模型行空 id 会被丢弃,不算错);
 *   - "invalidUrl":启用切片 base_url 语法非法;
 *   - "none":一个启用的端点都没有(存在但全停用视同没有可用出口)。
 * 模型行:id trim(按 chat→openai 端点 url 的大小写口径归一),空 id 行
 * 丢弃,同 id 去重(首行胜出);enabled:false / vision≠auto / source=auto /
 * protocols 按行透传。
 *
 * 2026-10-28(OpenAI ChatGPT 订阅固定契约):ChatGPT 条目的端点由 Rust
 * 写盘漏斗规范回 canonical —— 前端**不拦**它的端点不完整 / 非法 / 全停用
 * 三类错误(否则「端点坏了 → 改不动 → 永远保存不了」的死锁)。前端只负责
 * 把草稿原样交给 Rust,**不复制 canonical URL**(单一事实源在目录)。
 */
export function normalizeProviderDraft(
  draft: ProviderDraft,
  existing: ModelProvider | null,
): { provider: ModelProvider } | { error: "incomplete" | "none" | "invalidUrl" } {
  // 固定契约条目:端点由服务端规范,前端不做端点完整性闸。
  const fixedContract = isChatgptUpstreamProvider(draft);
  const normEndpoint = (
    ep: EndpointSliceDraft | null,
  ): { base_url: string; wire?: string; enabled?: boolean } | null | "incomplete" | "invalidUrl" => {
    if (!ep) return null;
    const base_url = ep.base_url.trim();
    // 停用切片保留字段值原样落库(重新启用即恢复),不要求完整。
    if (ep.enabled === false) {
      return {
        base_url,
        ...(ep.wire !== undefined ? { wire: wireOf(ep) } : {}),
        enabled: false,
      };
    }
    // 固定契约条目:端点由服务端规范 —— 前端**不因**不完整 / 非法而拦下,
    // 原样交给 Rust(写盘漏斗规范回 canonical)。
    if (fixedContract) {
      return {
        base_url,
        ...(ep.wire !== undefined ? { wire: wireOf(ep) } : {}),
      };
    }
    if (!base_url) return "incomplete";
    if (!isValidBaseUrl(base_url)) return "invalidUrl";
    return {
      base_url,
      ...(ep.wire !== undefined ? { wire: wireOf(ep) } : {}),
    };
  };
  const anthropic = normEndpoint(draft.anthropic);
  const openai = normEndpoint(draft.openai);
  if (anthropic === "incomplete" || openai === "incomplete") {
    return { error: "incomplete" };
  }
  if (anthropic === "invalidUrl" || openai === "invalidUrl") {
    return { error: "invalidUrl" };
  }
  let chat: ChatEndpoint | null = null;
  if (draft.chat) {
    const base_url = normalizeBaseUrl(draft.chat.base_url);
    if (draft.chat.enabled !== false && !fixedContract) {
      if (!base_url) return { error: "incomplete" };
      if (!isValidBaseUrl(base_url)) return { error: "invalidUrl" };
    }
    chat = {
      base_url,
      reasoning_model:
        chatModelCase(base_url, draft.chat.reasoning_model ?? "") || null,
      thinking: draft.chat.thinking,
      max_context_messages: clampContextMessages(draft.chat.max_context_messages),
      ...(draft.chat.enabled === false ? { enabled: false } : {}),
    };
  }
  const anyEnabled = [chat, anthropic, openai].some((ep) => endpointEnabled(ep));
  if (!anyEnabled && !fixedContract) return { error: "none" };

  // 模型行归一化:目录预填(source === "auto")的 id 以目录为权威,仅
  // trim、不做大小写归一(2026-10-17 review C1:目录里大量混合大小写 id
  // —— `MiniMax-M2.5` / `DeepSeek-V4-Flash` / `meta-llama/Llama-3.3-…` —
  // 上游大小写敏感,静默小写化落库即 model-not-found);手工录入(source
  // 缺省 / "manual")沿用 v1 口径,大小写按 chat(缺则 openai)端点的
  // 归一化 url 判定(chatModelCase)。
  // 取舍注记(2026-10-17 review R2):ProviderDetail 里用户手工编辑目录行
  // 的 id 时**不摘除** source —— 有意的保真优先:编辑后仍按目录权威跳过
  // 大小写归一,保留用户键入的大小写(摘了反而会被小写化,方向更危险)。
  const models: ProviderModel[] = [];
  for (const row of draft.models) {
    const id = draftModelId(draft, row);
    if (!id) continue;
    if (models.some((m) => m.id === id)) continue;
    models.push({
      id,
      ...(row.vision !== "auto" ? { vision: row.vision } : {}),
      ...(row.enabled === false ? { enabled: false } : {}),
      ...(row.source ? { source: row.source } : {}),
      ...(row.protocols && row.protocols.length > 0
        ? { protocols: row.protocols }
        : {}),
      // 模型元数据透传(None 不落盘,与 Rust serde skip 同口径)。
      ...(row.context_window != null ? { context_window: row.context_window } : {}),
      ...(row.max_output_tokens != null
        ? { max_output_tokens: row.max_output_tokens }
        : {}),
      ...(row.display_name != null ? { display_name: row.display_name } : {}),
      // capabilities 透传(空数组不落盘,与 Rust serde skip 同口径)。
      ...(row.capabilities && row.capabilities.length > 0
        ? { capabilities: row.capabilities }
        : {}),
      // 思考显式声明(2026-10-22):`false` 也要落盘 —— 显式否定是
      // 「取消勾选真的关掉了」的载体,漏传就退回目录蒸馏(控件状态与
      // 实际行为相反)。
      ...(row.thinking !== undefined ? { thinking: row.thinking } : {}),
      // 思考档位(2026-10-24):显式声明空数组不落盘(与 Rust serde skip
      // 同口径);默认档 null 不落盘。
      ...(row.thinking_efforts && row.thinking_efforts.length > 0
        ? { thinking_efforts: row.thinking_efforts }
        : {}),
      ...(row.thinking_default != null
        ? { thinking_default: row.thinking_default }
        : {}),
      // Responses 经 Chat 转发(2026-11-21):只送显式 true(未配置 ≡ false,
      // 与 Rust 仅 true 落盘同口径);清除 = 摘键,不送 false。
      ...(row.responses_via_chat === true ? { responses_via_chat: true } : {}),
      // effective_thinking / effective_thinking_efforts 是 Rust 算出的
      // **计算字段**:编辑期只读,保存时**不回写**(Rust 读路径自己算)。
    });
  }

  // 名称回落:空名合法(旧 UI 同口径),回落到第一个启用模型的 id。
  const name =
    draft.name.trim() || models.find((m) => m.enabled !== false)?.id || models[0]?.id || "";

  // id 口径:p_ 形状原样;未上推旧 profile 的 m_ 占位 id 置空交给 Rust
  // 铸新 id,旧 id 定格进 legacy_entry_id。
  const isProviderId = /^p_[0-9a-f]{8}$/.test(draft.id);
  return {
    provider: {
      id: isProviderId ? draft.id : "",
      name,
      chat,
      anthropic: anthropic as ModelProvider["anthropic"],
      openai: openai as ModelProvider["openai"],
      ...(draft.preset_id ? { preset_id: draft.preset_id } : existing?.preset_id ? { preset_id: existing.preset_id } : {}),
      legacy_entry_id:
        existing?.legacy_entry_id ?? (isProviderId ? null : draft.id),
      models,
      ...(existing?.models_fetched_at ? { models_fetched_at: existing.models_fetched_at } : {}),
      ...(existing?.models_fetch_error ? { models_fetch_error: existing.models_fetch_error } : {}),
      // extra_headers 透传(2026-10-20 批次一 Task 1):本期 UI 无编辑控件,
      // 既有值原样透传,新增 provider 留空(不落盘)。以 draft.extraHeaders
      // 为权威 —— 已有 provider 的新增字段进草稿前 fetch 结果会带回来。
      extra_headers: extraHeadersToRecord(draft.extraHeaders),
    },
  };
}

/** 端点切片逐字段比较(wire 按 wireOf 缺省归一,enabled 一并比)。 */
function sameEndpoint(
  a: EndpointSliceDraft | null,
  b: EndpointSliceDraft | null,
): boolean {
  if (a === null || b === null) return a === b;
  return (
    a.base_url === b.base_url &&
    wireOf(a) === wireOf(b) &&
    endpointEnabled(a) === endpointEnabled(b)
  );
}

function sameChat(a: ChatSliceDraft | null, b: ChatSliceDraft | null): boolean {
  if (a === null || b === null) return a === b;
  return (
    sameEndpoint(a, b) &&
    a.reasoning_model === b.reasoning_model &&
    a.thinking === b.thinking &&
    a.max_context_messages === b.max_context_messages
  );
}

function sameExtraHeaders(
  a: Array<{ name: string; value: string }> | undefined,
  b: Array<{ name: string; value: string }> | undefined,
): boolean {
  const aList = a ?? [];
  const bList = b ?? [];
  if (aList.length !== bList.length) return false;
  return aList.every((x, i) => {
    const y = bList[i]!;
    return x.name === y.name && x.value === y.value;
  });
}

function sameModelRows(a: ModelRowDraft[], b: ModelRowDraft[]): boolean {
  if (a.length !== b.length) return false;
  return a.every((row, i) => {
    const other = b[i]!;
    return (
      row.id === other.id &&
      row.enabled === other.enabled &&
      row.vision === other.vision &&
      (row.source ?? "") === (other.source ?? "") &&
      (row.protocols ?? []).join(",") === (other.protocols ?? []).join(",") &&
      (row.context_window ?? null) === (other.context_window ?? null) &&
      (row.max_output_tokens ?? null) === (other.max_output_tokens ?? null) &&
      (row.display_name ?? null) === (other.display_name ?? null) &&
      (row.capabilities ?? []).join(",") === (other.capabilities ?? []).join(",") &&
      // 思考显式声明(2026-10-22 review S2-1):三态必须逐态可分 ——
      // `undefined`(未声明)/ `false`(显式否定)/ `true` 三者语义不同。
      // 归一用 `?? undefined`:**不能用 `||`** —— `false || undefined`
      // 会把「显式否定」和「未声明」混同,取消勾选就不算改动 → 草稿
      // 判「不脏」→ 切走时不弹丢弃确认 → 显式声明被静默丢弃。
      (row.thinking ?? undefined) === (other.thinking ?? undefined) &&
      // 思考档位(2026-10-24):集合按词表定序比较(顺序无语义)。
      (row.thinking_efforts ?? []).join(",") ===
        (other.thinking_efforts ?? []).join(",") &&
      (row.thinking_default ?? null) === (other.thinking_default ?? null) &&
      // Responses 经 Chat 转发(2026-11-21):未配置 ≡ false 归一比较
      // (草稿只有显式 true 一个非缺省值)。
      (row.responses_via_chat ?? false) === (other.responses_via_chat ?? false)
    );
  });
}

/** 草稿逐字段比较(apiKey / authKind 单列,由调用方用 dirty 标记判 ——
 *  authKind 的 dirty 语义见 ProviderDraft 注释:未脏时 payload 不回传)。 */
export function sameProviderDraft(a: ProviderDraft, b: ProviderDraft): boolean {
  return (
    a.name === b.name &&
    sameChat(a.chat, b.chat) &&
    sameEndpoint(a.anthropic, b.anthropic) &&
    sameEndpoint(a.openai, b.openai) &&
    sameExtraHeaders(a.extraHeaders, b.extraHeaders) &&
    sameModelRows(a.models, b.models)
  );
}
