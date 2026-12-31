import type { BindingOverview, ModelProvider, ProviderModel } from "./modelLibrary";
import {
  endpointEnabled,
  gatewayOpenAiSlices,
  isChatgptUpstreamProvider,
  modelProtocolCovers,
  profileProviderId,
  providerModelAlias,
  visionOf,
} from "./modelLibrary";
import { agentProtocol } from "./agents";
import type { GatewayCatalogRow, GatewayStatus } from "./gateway";
import { isBuiltinProvider } from "./builtinProvider";
import { isLocalBaseUrl } from "./localEndpoint";
import { providerCatalogContext, effectiveVisionSupport } from "./imageCapability";
import type { ProviderOAuthStatus } from "./providerOauth";
import { useStore, type LLMConfig } from "./store";

/**
 * 设置页重设计(2026-10-12 spec §4.2):模型条目可用状态,纯函数。
 * 2026-10-16(供应商分层 Task 11):入参从 ModelEntry 换 ModelProvider
 * (v2;端点不再带 model,可用性只看端点启用 —— 与 v1 同口径)。
 * tone: ok = 绿点可用;off = 灰点不可用。
 * (warn/黄点由 Task 8 用量探测的 auth 错误驱动,不在此纯函数内。)
 *
 * 2026-10-17(Phase 3 Task 4):OAuth 条目(auth_kind === "oauth")的可用性
 * 由第三参 OAuth 状态驱动 —— 不再看 keychain api key 存在性(keychain 里
 * 的 `llm_oauth_<p_id>` token 前端根本读不到,状态经 `provider_oauth_status`
 * 派生)。同时本模块承载凭据闸谓词(见文件末),供 8 处 gate 与 audit judge
 * 复用同一口径。
 */
export interface EntryAvailability {
  tone: "ok" | "off";
  /** i18n key 后缀:settings.json 的 models.status.<reasonKey> */
  reasonKey:
    | "ok"
    | "no_key"
    | "all_endpoints_disabled"
    | "not_logged_in"
    | "not_paid"
    | "oauth_expired";
}

export function providerAvailability(
  provider: ModelProvider,
  keyPresent: boolean | null,
  /** 该 provider 的 OAuth 状态(易失缓存;仅 auth_kind === "oauth" 时参与
   *  判定)。null / 缺省 = 状态未载 → 保守按未登录。 */
  oauth?: ProviderOAuthStatus | null,
): EntryAvailability {
  // 「全部端点停用」先于凭据判定(review Minor:oauth 分支此前不看端点,
  // 已登录但三个切片全停的条目显示绿点、实际发送必被
  // `model_provider_chat_no_endpoint` 拒)。与 api_key 分支同序。
  const anyEnabled =
    endpointEnabled(provider.chat) ||
    endpointEnabled(provider.anthropic) ||
    endpointEnabled(provider.openai);
  if (!anyEnabled) return { tone: "off", reasonKey: "all_endpoints_disabled" };
  // OAuth 条目:authorized → 可用;expired → 专门的过期 reasonKey
  // (提示重新登录);其余(pending / idle / denied / error / 未知)→ 复用
  // not_logged_in。api key 存在性对本形态无意义(keychain 里是 oauth token)。
  if (provider.auth_kind === "oauth") {
    if (oauth?.state === "authorized") return { tone: "ok", reasonKey: "ok" };
    if (oauth?.state === "expired") return { tone: "off", reasonKey: "oauth_expired" };
    return { tone: "off", reasonKey: "not_logged_in" };
  }
  if (!keyPresent) return { tone: "off", reasonKey: "no_key" };
  return { tone: "ok", reasonKey: "ok" };
}

export function builtinAvailability(loggedIn: boolean, paid: boolean): EntryAvailability {
  if (!loggedIn) return { tone: "off", reasonKey: "not_logged_in" };
  if (!paid) return { tone: "off", reasonKey: "not_paid" };
  return { tone: "ok", reasonKey: "ok" };
}

/** 凭据闸只看这三个字段(消费方可用窄 selector 拼出,不必持全量 LLMConfig)。 */
export type CredentialGateConfig = Pick<LLMConfig, "provider" | "baseUrl" | "apiKey">;

/**
 * 「有不依赖 OAuth 的凭据」(Phase 3 Task 4 裁决 8):内置(走 kaya 账号
 * JWT)/ 本地端点(免 key)/ 显式 apiKey。**旧空 key 假设的命名形态** ——
 * 8 处 gate 与 audit judge 原先各自内联的条件取反。
 *
 * 当前 active compound id 指向 OAuth provider 时一律 false:切换认证方式
 * 可能留下旧 apiKey,但它不属于当前 OAuth 形态,不能误喂给直连 judge;
 * 本谓词不删除旧 key,用户显式切回 API Key 的回切体验不变。
 *
 * apiKey 用真值判定(**不 trim**,与旧 8 处 gate 的 `!llm.apiKey` 逐字一致;
 * 裁决 1 明文无 trim)。
 *
 * audit LLM judge 经 OpenAI 兼容端点**直连**上游,需要真实 apiKey(内置
 * 模式无个人 key,见 buildJudgeModel);OAuth token 只在 Rust 侧解析、前端
 * 拿不到,故 OAuth 激活时 judge 不可用 —— 判定 = 本谓词为真且非内置。
 *
 * 调用契约(2026-10-18 review Minor 5):本函数接收显式 `llm` 配置,但
 * OAuth 判定读的是 `useStore.getState().activeModelId` 对应的库 provider
 * —— 因此**只接受当前 store 的 llm 配置**(`useStore.getState().llm` 的
 * 三字段投影,两个既有调用方 SettingsAudit / buildJudgeModel 同此口径)。
 * 传入历史 / 推测的其它配置会让 key 判定与 OAuth 判定指向不同配置,结果
 * 无意义;需要那种判定时应先扩展本谓词的签名,不要混用。
 */
export function hasUsableApiKeyCredential(llm: CredentialGateConfig): boolean {
  const st = useStore.getState();
  const activeProvider = st.modelLibraryProviders.find(
    (p) => p.id === profileProviderId(st.activeModelId),
  );
  if (activeProvider?.auth_kind === "oauth") return false;
  return isBuiltinProvider(llm.provider) || isLocalBaseUrl(llm.baseUrl) || !!llm.apiKey;
}

/**
 * 聊天凭据闸(Phase 3 Task 4 裁决 1):8 处「缺 apiKey 且非内置非本地 →
 * 拦回合」站点的**单一实现**。新增 OAuth 放行分支:当前 active 模型对应的
 * 库 provider 声明 auth_kind === "oauth" 时放行 —— 凭据(token 包)由
 * Rust 侧 `resolve_bearer` 在发送期解析,**前端不做 token 存在性检查**
 * (「不把 token 读回前端」是硬口径);未登录 / 过期由 Rust 返回
 * `oauth_not_logged_in` / `oauth_expired` 干净哨兵。
 *
 * 查不到(镜像未载 / legacy 裸 m_ id / 无 provider)→ false,保守回旧行为。
 */
export function hasUsableChatCredential(llm: CredentialGateConfig): boolean {
  if (hasUsableApiKeyCredential(llm)) return true;
  const st = useStore.getState();
  const provider = st.modelLibraryProviders.find(
    (p) => p.id === profileProviderId(st.activeModelId),
  );
  return provider?.auth_kind === "oauth";
}

/** bindings(agent_id → { provider_id, model_id, via_gateway })反查:哪些
 *  agent 正**经网关在用**这条 provider。via 过滤(2026-10-15 UI 收敛,spec
 *  §20.5):严格边界下 via !== true 的绑定只是占位(Revoke,库模型不直达
 *  该 agent),「在用」标签只统计 `via_gateway === true`;
 *  `via_gateway: null`(未回填的老 binding)按「不在用」处理 —— 正常读
 *  路径(model_library_overview → adopt_locked → backfill)已回填,不会
 *  带 null 出门,这里是容错兜底。按 agent_id 字典序保稳。
 *  2026-10-16(Task 11):bindings 值升格为 v2 对象(provider_id +
 *  model_id);「在用」按 provider 粒度统计(模型级细分归 Agents 面板)。 */
export function boundAgentIds(
  providerId: string,
  bindings: Record<string, BindingOverview>,
): string[] {
  return Object.keys(bindings)
    .filter(
      (agentId) =>
        bindings[agentId]?.provider_id === providerId &&
        bindings[agentId]?.via_gateway === true,
    )
    .sort();
}

// ─── 2026-10-19(全量模型目录 Task 15):网关目录合并 ─────────────────────
// Agents 详情页「模型网关」卡的「网关模型目录」区块:库 (provider, model)
// 为行全集,gateway_get_status.catalog 状态行按 `<provider_id>:<model_id>`
// join 补路由真相(alias / 凭据就绪 / 适配 / 协议切片 / 模型元数据)。

/** `mergeGatewayCatalog` 的库侧输入:全量 provider + 绑定表 + 当前卡片
 *  agent(binding 的 provider 是排序桶 0 的判定锚)。 */
export interface GatewayCatalogLibrary {
  providers: ModelProvider[];
  /** model_library_overview 的 bindings(agent_id → 绑定)。 */
  bindings: Record<string, BindingOverview>;
  /** 排序桶 0/3 的判定锚:绑定 agent。`null` = agent 无关模式(Settings →
   *  网关只读目录,Task 16):不提升绑定 provider,也没有「该 agent 不可
   *  服务」桶 —— 可服务性改由 `servableAgentIds` 逐行投影。 */
  agentId: string | null;
}

/** 合并产物行:GatewayCatalogRow 的字段全集 + 库侧合并标记。 */
export interface MergedGatewayRow {
  /** 身份键 `<provider_id>:<model_id>`。 */
  key: string;
  provider_id: string;
  model_id: string;
  provider_name: string;
  display_name: string;
  /** `kaya/<别名段>` 全形状。 */
  alias: string;
  anthropic: boolean;
  openai: boolean;
  openai_chat: boolean;
  openai_responses: boolean;
  responses_compact_passthrough: boolean | null;
  anthropic_count_tokens_passthrough: boolean | null;
  /** 模型停用态以库为准(状态行 enabled 实际恒定 true —— 停用的模型根本
   *  进不了网关目录,UI 目录仍要列出并给「模型已停用」原因)。 */
  enabled: boolean;
  credential_ready: boolean;
  context_window: number | null;
  max_output_tokens: number | null;
  vision: boolean;
  /** 思考能力(2026-10-22):状态行优先(Rust 已合并 显式声明 ∪ 目录
   *  reasoning 蒸馏);缺状态行时用库侧 Rust 算出的有效值
   *  (`effective_thinking` = 显式声明 > capabilities > 目录蒸馏)——
   *  推导点只在 Rust 一处,前端不再自己手推。 */
  thinking: boolean;
  source: string;
  /** 适配徽标(单值,wire 兼容):"responses_to_chat"(Responses 切片由 Chat
   *  上游适配而来)| "chat_to_responses" / "anthropic_to_responses"(ChatGPT
   *  订阅的反向适配:入站协议 → Responses 上游)| null(无适配 / 原生)。 */
  adapter: string | null;
  /** 该行实际使用的**全部**适配形态(2026-10-28):一行可能同时有多个
   *  协议(ChatGPT 订阅行 = Chat→Responses + Anthropic→Responses),单值
   *  `adapter` 表达不了 → 另出全集(库侧推导 ∪ 状态行声明)。 */
  adapters: string[];
  /** 状态目录独有、库中已无该 (provider, model) 的行(快照陈旧 / 接管
   *  期间残留):UI 提示「不会经网关」。 */
  foreign: boolean;
}

/** 行协议切片的最小形状(`rowServableForAgent` / `servableAgentIds` 只读
 *  切片,merged 行与裸状态行结构兼容)。 */
export interface CatalogProtocolSlices {
  anthropic: boolean;
  openai_chat: boolean;
  openai_responses: boolean;
}

/** 行对指定 agent 的协议可服务性(claude-code 只认 anthropic 切片;
 *  kimi-code / opencode 认 Chat 切片(含 chat 回退);codex 认 Responses
 *  切片(含 Responses→Chat 适配衍生 —— 与 Rust `slice_kind` / 网关
 *  `expand_catalog_rows` 同口径)。 */
function rowServableForAgent(row: CatalogProtocolSlices, agentId: string): boolean {
  switch (agentProtocol(agentId)) {
    case "anthropic":
      return row.anthropic;
    case "openai":
      return agentId === "codex" ? row.openai_responses : row.openai_chat;
    default:
      return false;
  }
}

export function agentCatalogRouteBadge(row: MergedGatewayRow, agentId: string): string | null {
  if (!rowServableForAgent(row, agentId)) return null;
  if (agentId === "codex" && row.adapter === "responses_to_chat") return "adapter";
  if (agentId === "claude-code" && row.adapters.includes("anthropic_to_responses")) {
    return "anthropicToResponses";
  }
  if (
    (agentId === "kimi-code" || agentId === "opencode") &&
    row.adapters.includes("chat_to_responses")
  ) {
    return "chatToResponses";
  }
  return "nativeRoute";
}

/** 网关目录覆盖的四家内置 agent(Settings → 网关只读目录「可服务 agent」
 *  标签的固定清单,design §10.2;顺序 = claude-code 在前,openai 族按
 *  catalog_builtin 出现序)。 */
export const GATEWAY_CATALOG_AGENT_IDS = [
  "claude-code",
  "kimi-code",
  "opencode",
  "codex",
] as const;

/** 目录行可服务的内置 agent 清单(`GATEWAY_CATALOG_AGENT_IDS` 的子序列,
 *  与 `rowServableForAgent` 同口径的 agent 无关投影;空数组 = 没有任何
 *  内置 agent 能消费该行)。Settings → 网关只读目录的「可服务 agent」
 *  标签数据源(Task 16)。 */
export function servableAgentIds(row: CatalogProtocolSlices): string[] {
  return GATEWAY_CATALOG_AGENT_IDS.filter((id) => rowServableForAgent(row, id));
}

/** 库侧协议切片推导(网关 `expand_catalog_rows` 的 TS 镜像,状态行缺失时
 *  的兜底)。2026-11-21 Task 3(审查修复):选路**不再复制 selector** ——
 *  openai 族两切片直接调单一事实源 `gatewayOpenAiSlices`
 *  (Rust `gateway_protocol_slice` 同口径:chat 基底优先序、原生优先、
 *  显式 `responses_via_chat` 强制、强制但无 Chat 无切片、ChatGPT 恒原生),
 *  本函数只做模型覆盖门 + Responses 徽标投影;anthropic 切片保持
 *  端点可用 ∧ 协议覆盖的独立判定。
 *
 *  2026-10-28(OpenAI ChatGPT 订阅固定契约):ChatGPT 行的三切片都落到**同一个**
 *  Responses 上游 —— Chat 入站走 Chat→Responses 适配、Anthropic 入站走
 *  Anthropic→Responses 适配、Responses 切片**原生**(不再是 Chat 合成的
 *  responses_to_chat)。
 */
function librarySlices(p: ModelProvider, m: ProviderModel): {
  anthropic: boolean;
  openai_chat: boolean;
  openai_responses: boolean;
  adapter: string | null;
  adapters: string[];
} {
  const usable = (ep: { base_url: string; enabled?: boolean } | null) =>
    ep != null && ep.enabled !== false && ep.base_url.trim() !== "";
  const anthropic = usable(p.anthropic) && modelProtocolCovers(m, "anthropic");
  // 模型协议归属不覆盖 openai → 两个 openai 切片都没有(端点可用性不再
  // 单独算);覆盖时才走统一选路镜像。
  const coversOpenai = modelProtocolCovers(m, "openai");
  const routed = coversOpenai
    ? gatewayOpenAiSlices(p, m)
    : { chatBaseUrl: null, responsesBaseUrl: null, responsesViaChat: false };
  const openai_chat = routed.chatBaseUrl !== null;
  const openai_responses = routed.responsesBaseUrl !== null;
  let adapter: string | null = null;
  const adapters: string[] = [];
  if (isChatgptUpstreamProvider(p)) {
    // **反向**适配(Chat / Anthropic 入站 → Responses 上游;Responses 切片
    // 在 ChatGPT 上游是原生的)。单值 `adapter` 与 Rust `catalog_row_wire`
    // 同口径(按 Protocol 序取首个带适配的切片 —— Anthropic 在 OpenAiChat
    // 之前),保持 wire 兼容。
    if (openai_chat) adapters.push("chat_to_responses");
    if (anthropic) adapters.push("anthropic_to_responses");
    adapter = anthropic
      ? "anthropic_to_responses"
      : openai_chat
        ? "chat_to_responses"
        : null;
  } else if (openai_responses && routed.responsesViaChat) {
    // 正向适配(原生优先已被 mirror 判定:走到这里即无原生或显式强制)。
    adapter = "responses_to_chat";
    adapters.push("responses_to_chat");
  }
  return { anthropic, openai_chat, openai_responses, adapter, adapters };
}

/** 该行是否走「反向适配」(Chat / Anthropic 入站 → Responses 上游,
 *  2026-10-28):ChatGPT 订阅行的判定。
 *
 *  徽标用**中性**文案(「Responses 上游适配」)而不是逐协议标注 —— 一行
 *  同时有多个协议,按协议逐个标注会在 Codex 行上误导成「Anthropic→
 *  Responses」。判据 = 单值 `adapter` ∪ 全集 `adapters`(库侧推导 ∪
 *  状态行声明)。 */
export function rowHasResponsesUpstreamAdapter(row: {
  adapter: string | null;
  adapters?: string[];
}): boolean {
  if (
    row.adapter === "chat_to_responses" ||
    row.adapter === "anthropic_to_responses"
  ) {
    return true;
  }
  const list = row.adapters ?? [];
  return (
    list.includes("chat_to_responses") || list.includes("anthropic_to_responses")
  );
}

/** (provider, model) 的目录展示名(Rust `provider_model_display` 镜像:
 *  "Provider (model)";provider 名空 → 模型 id;模型 id 空或与 provider 名
 *  同(大小写不敏感)→ 只显示 provider 名)。 */
function providerModelDisplay(p: ModelProvider, m: ProviderModel): string {
  const name = p.name.trim();
  const model = m.id.trim();
  if (name === "") return model === "" ? p.name : model;
  if (model === "" || model.toLowerCase() === name.toLowerCase()) return name;
  return `${name} (${model})`;
}

/**
 * 合并网关目录(纯函数,2026-10-19 全量模型目录 Task 15):
 *  - 行全集 = 库 (provider, model) 展开;状态行按 key join 补 alias /
 *    credential_ready / adapter / 协议切片 / 模型元数据(状态行优先);
 *  - 缺状态行(网关未跑 / 行不在快照)→ credential_ready=false、alias 经
 *    `providerModelAlias` 库回退链推导(slug → legacy_entry_id →
 *    provider_id)、协议切片按库端点推导;
 *  - 状态目录独有的行标 `foreign`(库中已无该条目),排最后;
 *  - 排序与 Rust `project_catalog_rows` 写入桶一致(agentId 非空时):绑定
 *    provider(0)→ 同协议原生(1)→ 适配行(2)→ 该 agent 不可服务(3)→
 *    foreign(4);桶内绑定模型优先,再 provider_name / model_id 字典序。
 *    `agentId = null`(agent 无关,Settings → 网关只读目录)时无桶 0/3:
 *    原生(1)→ 适配行(2)→ foreign(4)。
 */
export function mergeGatewayCatalog(
  library: GatewayCatalogLibrary,
  /** 只读 catalog 切片:调用方传整个 GatewayStatus 或裸 { catalog } 均可
   *  (测试 / Task 16 的只读目录区块不需要其余状态字段)。 */
  status: Pick<GatewayStatus, "catalog"> | null,
): MergedGatewayRow[] {
  const statusByKey = new Map<string, GatewayCatalogRow>();
  for (const r of status?.catalog ?? []) {
    statusByKey.set(`${r.provider_id}:${r.model_id}`, r);
  }
  // 排序桶 0 的判定锚:绑定 provider id(含 legacy_entry_id 反查命中);
  // agent 无关模式(agentId=null)无锚。
  const binding =
    library.agentId == null ? undefined : library.bindings[library.agentId];
  const boundProviderIds = new Set<string>();
  if (binding) {
    boundProviderIds.add(binding.provider_id);
    for (const p of library.providers) {
      if (p.legacy_entry_id != null && p.legacy_entry_id === binding.provider_id) {
        boundProviderIds.add(p.id);
      }
    }
  }
  const isBoundModel = (r: MergedGatewayRow) =>
    binding != null &&
    boundProviderIds.has(r.provider_id) &&
    r.model_id === binding.model_id;

  const rows: MergedGatewayRow[] = [];
  const seen = new Set<string>();
  for (const p of library.providers) {
    const context = providerCatalogContext(p);
    for (const m of p.models) {
      const key = `${p.id}:${m.id}`;
      seen.add(key);
      const s = statusByKey.get(key) ?? null;
      const slices = librarySlices(p, m);
      rows.push({
        key,
        provider_id: p.id,
        model_id: m.id,
        provider_name: s?.provider_name ?? p.name,
        display_name:
          s?.display_name ??
          (m.display_name?.trim() ? m.display_name.trim() : providerModelDisplay(p, m)),
        alias: s?.alias ?? providerModelAlias(p, m),
        anthropic: s?.anthropic ?? slices.anthropic,
        openai: s?.openai ?? (slices.openai_chat || slices.openai_responses),
        openai_chat: s?.openai_chat ?? slices.openai_chat,
        openai_responses: s?.openai_responses ?? slices.openai_responses,
        responses_compact_passthrough: s?.responses_compact_passthrough ??
          ((s?.openai_responses ?? slices.openai_responses) &&
            (s ? s.adapter : slices.adapter) !== "responses_to_chat" &&
            !isChatgptUpstreamProvider(p)),
        anthropic_count_tokens_passthrough: s?.anthropic_count_tokens_passthrough ??
          ((s?.anthropic ?? slices.anthropic) && !slices.adapters.includes("anthropic_to_responses") &&
            s?.adapter !== "anthropic_to_responses"),
        enabled: m.enabled !== false,
        credential_ready: s?.credential_ready ?? false,
        context_window: s?.context_window ?? m.context_window ?? null,
        max_output_tokens: s?.max_output_tokens ?? m.max_output_tokens ?? null,
        // 2026-10-24 review 阻塞修复:视觉徽标走**完整有效链**(显式 on/off →
        // 目录模态 → LiteLLM → fail-safe false),与 Rust
        // `vision_effective_with_catalog` / Composer 的 `imageCapability`
        // 同一实现(`effectiveVisionSupport`)。此前这里只看目录、且「未知
        // 不算否」—— 显式 on 被目录 text 覆盖、显式 off 被目录 image 覆盖、
        // 目录未知时不查 LiteLLM,徽标会随网关启停翻转。未知在两处都按
        // false(Rust 投影同口径)。
        vision: s?.vision ?? (effectiveVisionSupport(m.id, visionOf(m), p, context) === "yes"),
        // 2026-10-22(review F4):兜底改用 Rust 算出的有效值
        // (`effective_thinking` = 显式声明 > capabilities > 目录
        // reasoning 蒸馏,单一推导点)。此前兜底在前端手推 capabilities ——
        // 网关一关(gateway_get_status.catalog 空)就只剩目录蒸馏值的
        // 模型徽标消失,同一模型同一行的徽标随网关开关闪没(与 Rust
        // 分叉)。**前端不再自己推导 thinking**。
        thinking: s?.thinking ?? m.effective_thinking ?? false,
        source: s?.source ?? m.source ?? "manual",
        // 2026-11-21 Task 3(review):带实时状态行时**以快照为准** ——
        // `adapter:null` 就是该快照里的 Responses 原生,不得 `??` 回退成
        // 库推导(草稿 / 刚保存的库会把待生效路由标成已生效,徽标随保存
        // 瞬间跳变)。只有缺状态行(网关未跑)才用库推导兜底。
        adapter: s ? s.adapter : slices.adapter,
        // 适配形态全集(2026-10-28):库侧推导 ∪ 状态行声明(状态行只带一个
        // 适配形态,库里能看出全部 —— 一行多协议时单值字段表达不了)。
        // 2026-11-21 Task 3(review):状态行在时库推导的**正向**适配
        // (responses_to_chat)不得覆盖快照(同 `adapter` 口径);反向适配
        // (chat_to_responses / anthropic_to_responses)仅在**对应快照切片
        // 可用**时沿用库推导,避免把待更新路由当已生效。
        adapters: s?.adapters ?? (s
          ? [
              ...(s.adapter ? [s.adapter] : []),
              ...(s.openai_chat &&
              slices.adapters.includes("chat_to_responses")
                ? ["chat_to_responses"]
                : []),
              ...(s.anthropic &&
              slices.adapters.includes("anthropic_to_responses")
                ? ["anthropic_to_responses"]
                : []),
            ]
          : slices.adapters),
        foreign: false,
      });
    }
  }
  // 状态目录独有行(库中已无):foreign,排最后。
  for (const s of status?.catalog ?? []) {
    const key = `${s.provider_id}:${s.model_id}`;
    if (seen.has(key)) continue;
    rows.push({
      key,
      provider_id: s.provider_id,
      model_id: s.model_id,
      provider_name: s.provider_name,
      display_name: s.display_name,
      alias: s.alias,
      anthropic: s.anthropic,
      openai: s.openai,
      openai_chat: s.openai_chat,
      openai_responses: s.openai_responses,
      responses_compact_passthrough: s.responses_compact_passthrough ?? null,
      anthropic_count_tokens_passthrough: s.anthropic_count_tokens_passthrough ?? null,
      enabled: s.enabled,
      credential_ready: s.credential_ready,
      context_window: s.context_window,
      max_output_tokens: s.max_output_tokens,
      vision: s.vision,
      thinking: s.thinking,
      source: s.source,
      adapter: s.adapter,
      // 状态目录独有行只有状态行声明的适配形态。
      adapters: s.adapters ?? (s.adapter ? [s.adapter] : []),
      foreign: true,
    });
  }

  const bucketOf = (r: MergedGatewayRow): number => {
    if (r.foreign) return 4;
    // agent 无关模式(agentId=null)无桶 0(绑定提升)/ 桶 3(该 agent 不可
    // 服务)—— 可服务性由调用方经 servableAgentIds 逐行投影。
    if (library.agentId != null) {
      if (boundProviderIds.has(r.provider_id)) return 0;
      if (!rowServableForAgent(r, library.agentId)) return 3;
    }
    if (r.adapter === "responses_to_chat") return 2;
    return 1;
  };
  rows.sort((a, b) => {
    const d = bucketOf(a) - bucketOf(b);
    if (d !== 0) return d;
    // 桶内绑定模型优先(与 Rust `b.is_bound_model.cmp(&a...)` 同序)。
    const ba = isBoundModel(a) ? 0 : 1;
    const bb = isBoundModel(b) ? 0 : 1;
    if (ba !== bb) return ba - bb;
    return (
      a.provider_name.localeCompare(b.provider_name) ||
      a.model_id.localeCompare(b.model_id) ||
      a.key.localeCompare(b.key)
    );
  });
  return rows;
}

/** 合并行的不可用原因(目录行灰显文案,design §10.1 四因):模型停用 >
 *  端点缺失(该 agent 协议族一个切片都没有)/ 协议不支持(有别的族切片但
 *  不覆盖该 agent)/ 缺少凭据(协议可服务才谈凭据)。可用 → null。 */
export type MergedRowUnavailableReason =
  | "modelDisabled"
  | "noEndpoint"
  | "protocol"
  | "noCredential";

export function mergedRowReason(
  row: MergedGatewayRow,
  agentId: string,
): MergedRowUnavailableReason | null {
  if (!row.enabled) return "modelDisabled";
  if (!rowServableForAgent(row, agentId)) {
    return row.anthropic || row.openai ? "protocol" : "noEndpoint";
  }
  if (!row.credential_ready) return "noCredential";
  return null;
}

/** agent 无关的合并行不可用原因(Settings → 网关只读目录,Task 16;
 *  design §10.2):模型停用 > 无 agent 可服务(端点缺失/协议族切片齐全但
 *  没有任何内置 agent 能消费)> 缺少凭据。凭据只在网关在跑时才算原因
 *  —— 未跑时凭据状态未知,与 Agents 卡 `rowReason` 的口径一致。 */
export function mergedRowReasonGlobal(
  row: MergedGatewayRow,
  gatewayLive: boolean,
): MergedRowUnavailableReason | null {
  if (!row.enabled) return "modelDisabled";
  if (servableAgentIds(row).length === 0) {
    return row.anthropic || row.openai ? "protocol" : "noEndpoint";
  }
  if (gatewayLive && !row.credential_ready) return "noCredential";
  return null;
}

/** 目录分组:行已按写入桶排序,相邻同 provider 的行归一组(组头 =
 *  provider_name;foreign 行(provider 已不在库)自然成末组)。
 *  SettingsAgents 网关卡与 SettingsGateway 只读目录共用(Task 16 抽出)。 */
export interface GatewayCatalogGroup {
  providerId: string;
  providerName: string;
  rows: MergedGatewayRow[];
}

export function groupCatalogRows(rows: MergedGatewayRow[]): GatewayCatalogGroup[] {
  const groups: GatewayCatalogGroup[] = [];
  for (const row of rows) {
    const last = groups[groups.length - 1];
    if (last && last.providerId === row.provider_id) {
      last.rows.push(row);
    } else {
      groups.push({
        providerId: row.provider_id,
        providerName: row.provider_name,
        rows: [row],
      });
    }
  }
  return groups;
}
