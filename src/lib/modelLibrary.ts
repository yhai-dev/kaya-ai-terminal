import { cachedProviderContracts } from "./providerCatalog";
// 统一模型库(2026-09-10,统一模型库 Task 2;2026-10-16 供应商分层
// Task 11 换 v2)—— Rust 侧 `~/.kaya/model-library.json` 的 TS 镜像与
// 读写包装。
//
// 单一事实源在 Rust(src-tauri/src/model_library.rs)。v2 数据模型是两层:
// 一个 ModelProvider(供应商)携带三个可选协议端点 chat / anthropic /
// openai(**端点不再带 model**)与一份模型清单 `models: ProviderModel[]`
// (模型级 enabled / vision / protocols 归属);API key 只在 OS keychain
// (provider 级,key 名 `llm_api_key_<p_id>`)。store 的
// `modelLibraryProviders` / `modelProfiles` 只是本库的**运行时镜像**(不落
// localStorage),Settings 与 Agents 面板都从同一批 provider 取数。
//
// Chat 消费能力推导(纯读取侧回退,不改数据;与 Rust
// `agent_model_sync::usable_v2` / `model_protocol_covers` 同口径):
//   - 端点可用 ⟺ 切片存在 + enabled(缺省 true)+ base_url trim 后非空;
//   - Chat 可用 ⟺ chat 端点可用且模型 protocols 覆盖 "chat",否则回退
//     openai 端点(同为 OpenAI 兼容 chat-completions 语义;回退时 chat
//     附加字段取默认值);两路都不通 → 该 (provider, model) 不进 Chat 列表;
//   - claude-code 用 anthropic 端点(不回退);kimi-code / opencode /
//     codex 用 openai 端点,缺失 / 停用时回退 chat 端点。
//
// Chat profile 的 id 编码为 `<provider_id>:<model_id>`(ModelSwitcher
// 选中态与 keychain key 推导的回解析锚点;provider id 是 p_+8hex 不含
// ":",模型 id 可含 ":" —— 一律按**第一个**冒号切分)。

import { invoke } from "@tauri-apps/api/core";
import { defaultLLM, type ModelProfile } from "./store";
import { refreshRunningAgentStatuses } from "./runningAgents";
import { isBuiltinProvider, type LlmProvider } from "./builtinProvider";

export type WireKind = "chat" | "responses" | "both";

/**
 * 模型级「图片输入(多模态)」三态声明(2026-10-03 设计修订;2026-10-16
 * v2 起从条目级下沉到 `ProviderModel.vision`):"auto"(缺省)= 按 LiteLLM
 * 蒸馏快照查表(src/lib/imageCapability.ts);"on" = 用户显式声明支持;
 * "off" = 显式声明不支持。Rust 侧 None/"auto" 不落盘,读回来
 * undefined = "auto"。取值集合由 Rust upsert 校验锁死(同 thinking 先例)。
 */
export type VisionKind = "auto" | "on" | "off";

/** 读取模型的 vision 声明(缺省 / undefined = "auto",与 Rust serde 缺省同口径)。 */
export function visionOf(model: { vision?: string } | null | undefined): VisionKind {
  const v = model?.vision?.trim();
  return v === "on" || v === "off" ? v : "auto";
}

/** 上下文窗口的人类可读形态(2026-10-21 上下文窗口修复):**只读显示**
 * 用。2 幂系优先按 1024 进制(`1M` = 1048576、`256K` = 262144;商必须是
 * 2 的幂,避免把十进制整数错读成二进制),其余按十进制(`128000` →
 * `128K`、`200000` → `200K`、`1000000` → `1M`);都不整除按原值。
 * null / undefined → 空串(未知 = 回退缺省常量)。
 *
 * ⚠️ 这是**显示**口径:同一个 `1M` 既能指 1048576 也能指 1000000,
 * 不能用来反解析(编辑控件的存储值永远是精确 token 数)。 */
export function formatContextWindow(v: number | null | undefined): string {
  if (v == null || !Number.isFinite(v) || v <= 0) return "";
  const MIB = 1024 * 1024;
  if (v % MIB === 0) return `${v / MIB}M`;
  // 1024 幂系的 K(256K = 262144、128K = 131072):商是 2 的幂才按 1024
  // 进制,否则十进制(128000 → 128K、200000 → 200K)。
  if (v % 1024 === 0 && Number.isInteger(Math.log2(v / 1024))) {
    return `${v / 1024}K`;
  }
  if (v % 1_000_000 === 0) return `${v / 1_000_000}M`;
  if (v % 1000 === 0) return `${v / 1000}K`;
  return String(v);
}

/** 解析用户键入的上下文窗口(编辑控件失焦提交):纯 token 数(`1048576`)
 *  / `1M` / `256K`(K/M 一律按 1024 进制);空串 → null(留空 = 未知);
 *  无法解析 → null(调用方保留原值,不写垃圾)。
 *  防呆:任何结果 < 1024 一律拒绝(真实上下文窗口没有 < 1K 的;裸数字
 *  `"256"` 不会被静默当成 256 tokens 落库,2026-10-21 review I3)。 */
export function parseContextWindowTokens(raw: string): number | null {
  const s = raw.trim().toLowerCase();
  if (!s) return null;
  const m = /^(\d+(?:\.\d+)?)\s*([km])?$/.exec(s);
  if (!m) return null;
  const n = Number(m[1]);
  if (!Number.isFinite(n) || n <= 0) return null;
  const mult = m[2] === "m" ? 1024 * 1024 : m[2] === "k" ? 1024 : 1;
  const v = Math.round(n * mult);
  return v >= 1024 ? v : null;
}

/** v2 协议端点(anthropic / openai 切片):**不带 model**(模型在
 *  `ProviderModel` 层)。字段名与 Rust `ProviderEndpointV2` serde 一致。 */
export interface ProviderEndpoint {
  base_url: string;
  /**
   * OpenAI 兼容端点的 wire 能力声明(Rust `ProviderEndpointV2.wire` 的
   * 镜像)。缺省 / 未知 = "chat"(严格:未声明 = 不支持 Responses);"chat"
   * 由 Rust 跳过序列化,读回来 undefined。**只用于 Codex 选路镜像**
   * (`gatewayOpenAiSlices`);resolveEndpoint / drift 不看它。
   */
  wire?: string;
  /**
   * 2026-09-18(E53/E52b):停用标志(缺省 true;Rust 跳过序列化 true,
   * 读回来 undefined = 启用)。`null` 切片(从未配置)与 `enabled: false`
   * (配过但停用)分离:停用保留 base_url / wire,重新启用原样恢复。语义上
   * 停用视同「摘掉该端点」:resolveEndpoint / providerModelToProfile /
   * 选路镜像一律视为不可用,Rust 同步走与删除端点相同的 un-apply +
   * 清绑定路径。
   */
  enabled?: boolean;
}

/**
 * 读取端点的 wire 能力(缺省 / 未知一律按 "chat" 归一)。
 * `wire` 先 trim 再匹配(仅 trim,不做 lowercase —— 手工编辑出
 * `" BOTH "` 时 Rust 也按未知拒绝,两侧一致);消费方是
 * `gatewayOpenAiSlices` 选路镜像与 `effectiveEfforts` 等投影。
 */
export function wireOf(ep: { wire?: string } | null | undefined): WireKind {
  const w = ep?.wire?.trim();
  return w === "responses" || w === "both" ? w : "chat";
}

/** v2 chat 切片:**不带 model**;extras(reasoning/thinking/上下文窗口)
 *  是 provider 级默认,Chat 投影时附加到该 provider 的每个模型上。 */
export interface ChatEndpoint {
  base_url: string;
  reasoning_model: string | null;
  /** "auto" | "on" | "off"(Rust 侧 upsert 校验锁死取值集合) */
  thinking: "auto" | "on" | "off";
  max_context_messages: number | null;
  /** 停用标志(缺省 true),语义同 `ProviderEndpoint.enabled`。 */
  enabled?: boolean;
}

/** 端点切片是否启用(缺省 / undefined = 启用;与 Rust serde default 同口径)。 */
export function endpointEnabled(ep: { enabled?: boolean } | null | undefined): boolean {
  return ep != null && ep.enabled !== false;
}

/** v2 供应商下属的一个模型(Rust `ProviderModel` 镜像)。 */
export interface ProviderModel {
  /** 供应商侧模型 id。 */
  id: string;
  /** 模型级「图片输入」三态声明;缺省 undefined = "auto"
   *  (Rust 侧 None/"auto" 不落盘,同 wire/enabled 先例)。 */
  vision?: VisionKind;
  /** 模型级停用(缺省 true 不落盘):停用 = 不出现在 Chat 列表、不可绑定。 */
  enabled?: boolean;
  /** "auto" | "manual";缺省 "manual"(目录拉取的是 "auto"),"manual" 不落盘。 */
  source?: string;
  /**
   * 协议归属:["chat","anthropic","openai"] 子集;缺省 / 空数组 = 跟随
   * provider 全部启用端点(Rust `model_protocol_covers` 的缺省口径)。
   * 注意空数组不落盘,读回来是 undefined。
   */
  protocols?: string[];
  /** 网关别名 slug(spec §3.3):首次生成后定格不可变;缺省/缺席 → 别名
   *  回退 `kaya/<legacy_entry_id 或 p_id>` 形态(Rust 侧 None 不上 wire)。
   *  客户端入参一律被 Rust normalize 忽略(定格闸在服务端),这里只为
   *  读路径镜像。 */
  slug?: string | null;
  /** 模型上下文窗口(tokens;2026-10-19 全量目录 Task 1 元数据,可选,
   *  None 不落盘)。目录 / 在线发现可能携带;Settings 保存必须透传,否则
   *  草稿归一化会把元数据静默洗掉。 */
  context_window?: number | null;
  /** 单次最大输出 tokens(同上,可选元数据)。 */
  max_output_tokens?: number | null;
  /** 展示名(agent picker / 目录行的显示面;可选,None 不落盘)。 */
  display_name?: string | null;
  /** kimi-code 能力词表子集的显式声明(Rust `ProviderModel.capabilities`
   *  镜像;空数组不落盘)。2026-10-24 起详情页可编辑 `video_in` /
   *  `audio_in`(图片 / 工具是派生只读),其余词条原样透传。 */
  capabilities?: string[];
  /** 2026-10-22:模型行「思考」的**显式声明**(用户手工勾选 / 取消勾选
   *  写的就是这个字段)。`true` = 显式支持思考,`false` = 显式**不支持**
   *  (压过目录 reasoning 蒸馏 —— 取消勾选必须真的关掉,否则控件状态与
   *  实际行为相反);`undefined` = 未声明(由 capabilities / 目录蒸馏兜底)。 */
  thinking?: boolean;
  /** 2026-10-22:模型行「思考」的**有效值**(Rust 侧算好的单一推导点:
   *  显式声明 > capabilities > 目录 reasoning 蒸馏)。**计算字段** ——
   *  读路径填充,前端只用于展示(如复选框勾选态),**不得回写**给 Rust
   *  (回写会被写盘漏斗清掉,别制造无谓往返)。 */
  effective_thinking?: boolean;
  /** 2026-10-24:**用户显式声明**的思考档位(词表
   *  minimal/low/medium/high/xhigh/max/ultra,由 Rust 写盘漏斗归一 + 定序)。
   *  空/缺省 = 未声明,投影时回退目录 `reasoning_options`。 */
  thinking_efforts?: string[];
  /** 2026-10-24:默认思考档位(必须落在 `thinking_efforts` 内;缺省 =
   *  不指定,agent 自己按模型 / 全局默认解析)。 */
  thinking_default?: string | null;
  /** 2026-10-24:**有效档位**(显式声明 → 目录蒸馏;思考能力无效时为空)。
   *  与 `effective_thinking` 同一条纪律:**计算字段**,只读展示,
   *  不得回写。 */
  effective_thinking_efforts?: string[];
  /** 2026-11-21(Responses→Chat):模型级「Responses 经 Chat 转发」显式偏好。
   *  `true` = 该模型行经网关的入站 Responses 请求强制复用 Chat Completions
   *  切片(ResponsesToChat 适配),即使 provider 声明了原生 Responses 端点;
   *  未配置 / `false` ≡ 缺省(原生优先,无原生时自动走 Chat 适配)。
   *  与 Rust 同口径:**仅 `true` 落盘**(写盘漏斗只收显式 true),ChatGPT
   *  订阅的固定契约忽略该键(恒走原生 Responses)。 */
  responses_via_chat?: boolean;
}

/** (provider, model) 的对外网关别名全形状(Rust `provider_model_alias`
 *  的 TS 镜像,2026-10-19 全量目录 Task 15):模型级 slug → provider 级
 *  legacy_entry_id → provider_id,单源回退链 —— 状态目录行缺失时(网关未跑)
 *  前端按同一链推导别名,与网关解析口径零漂移。 */
export function providerModelAlias(p: ModelProvider, m: ProviderModel): string {
  const slug = m.slug?.trim();
  if (slug) return `kaya/${slug}`;
  const legacy = p.legacy_entry_id?.trim();
  if (legacy) return `kaya/${legacy}`;
  return `kaya/${p.id}`;
}

/** v2 模型库的一条供应商(Rust `ModelProvider` 镜像,字段 snake_case 一致)。 */
export interface ModelProvider {
  /** 空串 = 新增(upsert 时由 Rust 铸 `p_`+8hex);非空必须 ^p_[0-9a-f]{8}$。
   *  例外:尚未上推的旧 chat profile 以条目形状并回镜像时,id 暂为旧
   *  profile id(m_…,内存态占位,保存时由调用方置空交给 Rust 铸新 id)。 */
  id: string;
  name: string;
  /** 目录预设来源(Task 2 catalog id);缺省 null 不落盘。 */
  preset_id?: string | null;
  /** BYOK 聊天端点(可选;内置模型不走这里)。 */
  chat: ChatEndpoint | null;
  /** Anthropic 协议端点(claude-code 用;不回退)。 */
  anthropic: ProviderEndpoint | null;
  /** OpenAI 兼容端点(kimi-code / opencode / codex 用;chat 回退源)。 */
  openai: ProviderEndpoint | null;
  /** "api_key" | "oauth";缺省 "api_key" 不落盘(Phase 3 才写 oauth)。 */
  auth_kind?: string;
  /** 仅 v1 迁移 / 旧 profile 上推来的 provider:原 entry/profile id
   *  (m_…),定格不可变;网关 legacy 别名 `kaya/<m_id>` 永久可解析靠它。
   *  None 不落盘。 */
  legacy_entry_id?: string | null;
  /** 供应商的模型清单(可空 = 「模型清单尚未拉取」的中间态)。 */
  models: ProviderModel[];
  /** Phase 2 预留:模型清单拉取时间戳 / 失败原因(不落盘 = null)。 */
  models_fetched_at?: string | null;
  models_fetch_error?: string | null;
  /** provider 级自定义出站头(Rust `ModelProvider.extra_headers` 镜像;
   *  空表不落盘,读回来 undefined。值支持 `$KAYA_SESSION_FINGERPRINT`
   *  动态哨兵,网关注入期求值。准敏感:不回显到日志。 */
  extra_headers?: Record<string, string>;
}

/** 新 provider 的 id 铸造(p_ + 8hex,crypto 随机;形状与 Rust
 *  `is_valid_provider_id` / keychain key 白名单 `^[a-z0-9_]{1,64}$` 兼容)。 */
export function genProviderId(): string {
  return (
    "p_" +
    Array.from(crypto.getRandomValues(new Uint8Array(4)))
      .map((b) => b.toString(16).padStart(2, "0"))
      .join("")
  );
}

/** 列库(首次调用会触发 Rust 侧 legacy 导入与 v1→v2 迁移)。 */
export function modelLibraryList(): Promise<ModelProvider[]> {
  return invoke<ModelProvider[]>("model_library_list");
}

/** 显式全量同步;任一 Agent 收敛失败都会 reject。传入 `agentId` 时只有
 *  该 Agent 的收敛失败会 reject(「配置优化」只应用当前 agent 的提案,
 *  其它 agent 的历史冲突不得连坐)。 */
export function modelLibrarySync(agentId?: string): Promise<ModelProvider[]> {
  return agentId
    ? invoke<ModelProvider[]>("model_library_sync", { agent_id: agentId })
    : invoke<ModelProvider[]>("model_library_sync");
}

/**
 * Rust `model_library_upsert` 的返回形状(wire snake_case):`providers`
 * 是 upsert 后的全量列表(调用方一般再经 `model_library_list` 重读,不
 * 直接消费);`warnings` 是收敛阶段的非致命警告 sentinel(如
 * `agent_model_catalog_warning:no_binary` —— 绑定了该 provider 的 agent
 * 的 codex catalog 生成失败),由调用方经 `localizeAgentError` 逐条上屏;
 * 命令失败走 Err(无返回)。
 */
export interface ModelLibraryUpsertResult {
  providers: ModelProvider[];
  warnings: string[];
}

export interface ModelProviderEditorSnapshot {
  provider: ModelProvider;
  revision: string;
  excluded_model_ids: string[];
}

export type ModelProviderEdit =
  | { kind: "create" }
  | { kind: "update"; expected_revision: string; restore_model_ids: string[] };

export function modelLibraryEditorGet(providerId: string): Promise<ModelProviderEditorSnapshot> {
  return invoke("model_library_editor_get", { providerId });
}

/** 剥掉 Rust 读路径算出的 effective_thinking / effective_thinking_efforts。
 *  两个字段都只读展示、不得回写;thinking 与 thinking_efforts 是用户显式
 *  声明,必须保留(包括显式 false 与显式空集合的整行替换语义)。 */
function stripEffectiveThinking(provider: ModelProvider): ModelProvider {
  if (!Array.isArray(provider.models) || provider.models.length === 0) {
    return provider;
  }
  return {
    ...provider,
    models: provider.models.map((m) => {
      if (m.effective_thinking === undefined && m.effective_thinking_efforts === undefined) {
        return m;
      }
      const row: ProviderModel = { ...m };
      delete row.effective_thinking;
      delete row.effective_thinking_efforts;
      return row;
    }),
  };
}

/**
 * 新增/更新 provider。`apiKey` 只在用户显式输入新 key 时传 —— 传空/不传
 * 表示「保留现有 keychain key」;key 永不落库文件、永不进返回值。
 *
 * `clearApiKey`(2026-09-10 agent 绑定 spec §4.4)才让「删掉 key」这个意图
 * 可表达:api_key 非空时本参数被忽略;api_key 为空且本参数为真 = 在同一个
 * 锁内删掉 keychain 里的 `llm_api_key_<id>`。**必须经本参数而不是事后单独
 * 调 secretDelete** —— Rust 侧 upsert 内部要把 provider 改动收敛(sync)到
 * 已绑定的 agent 配置文件,同步在写盘前读 key;事后删 key 会让同步读到
 * 旧值。
 */
export function modelLibraryUpsert(
  provider: ModelProvider,
  edit: ModelProviderEdit,
  apiKey?: string | null,
  clearApiKey?: boolean,
): Promise<ModelLibraryUpsertResult> {
  return invoke<ModelLibraryUpsertResult>("model_library_upsert", {
    // 计算字段不回写(2026-10-22 review F4-6):见 stripEffectiveThinking。
    provider: stripEffectiveThinking(provider),
    edit,
    apiKey: apiKey ?? null,
    clearApiKey: clearApiKey ?? false,
  }).then((res) => {
    // provider 变更会改写 agent 卡片的绑定兜底模型段,重拉快照刷新(2026-09-20)
    refreshRunningAgentStatuses();
    return res;
  });
}

/** 按编辑版本删除 provider 与关联凭据。 */
export function modelLibraryDelete(id: string, expectedRevision: string): Promise<ModelProvider[]> {
  return invoke<ModelProvider[]>("model_library_delete", { id, expectedRevision }).then((providers) => {
    refreshRunningAgentStatuses();
    return providers;
  });
}

export interface ModelLibraryDiscoveryResult {
  provider_id: string;
  revision: string;
  status: "online" | "failed" | "static_only";
  model_ids: string[];
  fetched_at: string | null;
  error: string | null;
  skipped_secret_ids: number;
}

/** 只读候选，不刷新绑定或模型库镜像。 */
export function modelLibraryFetchModels(providerId: string): Promise<ModelLibraryDiscoveryResult> {
  return invoke("model_library_fetch_models", { providerId });
}

/**
 * 供应商连通性自检(Rust `model_provider_test_connection` 的返回镜像,wire
 * snake_case;2026-10-20 批次一 Task 7)。语义照 CC Switch `stream_check.rs`
 * —— **任何 HTTP 响应都算端点可达**,不验证凭据 / 模型可用性:
 *   - "ok":2xx/3xx(端点可达);
 *   - "auth":401/403(端点可达,凭据可能无效);
 *   - "http_status":其余状态码(`error` = "http_status:<code>");
 *   - "timeout":10 秒内没拿到响应;
 *   - "network":连接失败 / 预检失败(无端点 / 非法 base_url / 远程缺 key
 *     —— 这些**根本没发请求**,`error` 复用 `model_fetch_*` 哨兵族);
 *   - "skipped_oauth":OAuth 未登录 / 已过期(零网络);
 *   - "skipped_static_catalog":static-only 供应商(ChatGPT 订阅 —— 上游没有
 *     可依赖的 `/models` 契约,模型来自编译期静态目录)**零网络跳过**,不是
 *     失败(`error` = `model_fetch_static_catalog_only`,中性文案)。
 * 命令恒 resolve(不 reject),失败语义全在 status / error 里。
 */
export interface TestConnectionOutcome {
  status:
    | "ok"
    | "auth"
    | "http_status"
    | "timeout"
    | "network"
    | "skipped_oauth"
    | "skipped_static_catalog";
  latency_ms: number | null;
  error: string | null;
}

/**
 * 连通性自检(任何 HTTP 响应都算可达,不验证模型;**不写库**、无轮询)。
 * 手动触发(设置页供应商详情「测试连接」按钮),只在用户点击时发一次请求。
 */
export function modelProviderTestConnection(
  providerId: string,
): Promise<TestConnectionOutcome> {
  return invoke<TestConnectionOutcome>("model_provider_test_connection", {
    providerId,
  });
}

/**
 * 模型的协议归属判定(Rust `model_protocol_covers` 镜像):protocols 缺省 /
 * 空 = 覆盖全部;openai 族协议额外接受 "chat" 归属(chat 端点本身就是
 * OpenAI 兼容 chat-completions 语义,chat-only 归属的模型对 kimi-code /
 * opencode / codex 可绑定)。
 */
export function modelProtocolCovers(model: ProviderModel, protocol: string): boolean {
  const protocols = model.protocols ?? [];
  if (protocols.length === 0) return true;
  return (
    protocols.includes(protocol) ||
    (protocol === "openai" && protocols.includes("chat"))
  );
}

/** 端点可用性(投影/解析共用):切片存在 + 启用 + base_url trim 后非空
 *  (与 Rust `usable_v2` / `provider_endpoint_available` 同口径;v2 起
 *  model 不在端点上,不参与可用性判定)。
 *
 *  2026-10-28:导出给 SettingsAgents 的「协议归属不覆盖」判定复用 ——
 *  端点可用性只有一个口径,不许各处复制第三份谓词。 */
export function endpointUsable(ep: { base_url: string; enabled?: boolean } | null): boolean {
  return ep != null && ep.enabled !== false && ep.base_url.trim() !== "";
}

/** (provider, model) 的 OpenAI 族双切片选路(2026-11-21 Responses→Chat):
 *  Rust `agent_model_sync::gateway_protocol_slice` / `gateway_chat_base_url`
 *  的 TS 镜像 —— 默认绑定预选、Codex 解析、目录徽标、实例配置免 key
 *  复验与模型库控件共用的**单一**选路事实源,不许第二份口径。
 *
 *  - `chatBaseUrl`:入站 Chat 的实际出站地址。openai 切片可用且 wire 非
 *    `responses`(chat / both / 未知按 chat 归一)时优先 openai 地址,
 *    否则回退启用的 chat 切片;两者都不可用 → null。
 *  - `responsesBaseUrl`:入站 Responses 的实际出站地址。ChatGPT 固定契约
 *    恒走原生(无原生 → null,**绝不** ResponsesToChat);显式
 *    `responses_via_chat=true` 复用 Chat 切片(无 Chat → null,不得偷偷
 *    回原生);缺省原生优先,无原生时自动走 Chat 适配。
 *  - `responsesViaChat`:**有效**的入站 Responses 是否经 Chat 适配
 *    (原生优先的镜像结论)。默认绑定预选据此区分「原生候选」与
 *    「适配候选」。
 *
 * 入参用结构子集(Pick):目录控件等场景会传「合成清除 override 的模型」
 * 来求原生可用性。零 I/O、不读凭据。 */
export function gatewayOpenAiSlices(
  p: Pick<ModelProvider, "chat" | "openai" | "preset_id">,
  m: Pick<ProviderModel, "responses_via_chat">,
): { chatBaseUrl: string | null; responsesBaseUrl: string | null; responsesViaChat: boolean } {
  const openai = endpointUsable(p.openai) ? p.openai! : null;
  const wire = openai ? wireOf(openai) : "chat";
  const nativeResponses = wire === "responses" || wire === "both";
  // Chat 切片优先级(Rust `gateway_chat_base_url` 同口径)。
  const chatBaseUrl =
    openai && wire !== "responses"
      ? openai.base_url.trim()
      : endpointUsable(p.chat)
        ? p.chat!.base_url.trim()
        : null;
  // ChatGPT 固定契约:入站 Responses 只认原生切片。目录尚未加载时,
  // 已知 preset 也不能按普通供应商的适配规则投影。
  const chatgptContract = isChatgptUpstreamProvider(p)
    || (cachedProviderContracts() === null && p.preset_id?.trim() === "openai-chatgpt");
  if (chatgptContract) {
    return {
      chatBaseUrl,
      responsesBaseUrl: nativeResponses && openai ? openai.base_url.trim() : null,
      responsesViaChat: false,
    };
  }
  if (m.responses_via_chat === true) {
    // 显式偏好:复用 Chat 切片适配;无 Chat 切片 → 没有切片。
    return { chatBaseUrl, responsesBaseUrl: chatBaseUrl, responsesViaChat: true };
  }
  if (nativeResponses && openai) {
    return { chatBaseUrl, responsesBaseUrl: openai.base_url.trim(), responsesViaChat: false };
  }
  // 自动行为:无原生但有可用 Chat → 适配(缺省 / false 的既有形态)。
  return { chatBaseUrl, responsesBaseUrl: chatBaseUrl, responsesViaChat: chatBaseUrl !== null };
}

/** 特殊上游契约只读 Rust 目录事实;未加载时由投影层 fail-closed。 */
export function isChatgptUpstreamProvider(p: { preset_id?: string | null }): boolean {
  return cachedProviderContracts()?.some((row) => row.id === p.preset_id?.trim()
    && row.upstream_flavor === "chatgpt_responses") ?? false;
}

/**
 * (provider, model) → Chat 运行时 profile(镜像形状)。四分支:
 *  1. chat 端点可用且模型 protocols 覆盖 "chat" → chat profile(附加字段
 *     取 provider.chat 默认);
 *  2. 否则 openai 端点可用且覆盖 "openai"(含 "chat" 归属)→ openai
 *     回退 profile(附加字段取默认值,与内置条目同源);
 *  3. 两路都不通 → null(该模型不出现在 Chat 的模型列表里);
 *  4. `m.enabled === false` → null(模型级停用视同缺席)。
 * profile `id` = `<provider_id>:<model_id>`。
 *
 * 2026-10-27(OpenAI ChatGPT 订阅):`openai-chatgpt` preset **一律返回
 * null** —— 它只服务四家 Agent 经网关的 Responses 适配;kaya 自身走 rig
 * 的 Chat Completions(与 ChatGPT backend 的 Responses 协议不通),且
 * ChatGPT 上游强制账号身份头。判据来自 Rust 目录显式 upstream_flavor;
 * 契约未就绪时 preset 不参与 Chat 投影。
 */
export function providerModelToProfile(
  p: ModelProvider,
  m: ProviderModel,
): ModelProfile | null {
  if (m.enabled === false) return null;
  if (p.preset_id?.trim() && cachedProviderContracts() === null) return null;
  if (isChatgptUpstreamProvider(p)) return null;
  const chat = p.chat && endpointUsable(p.chat) && modelProtocolCovers(m, "chat")
    ? p.chat
    : null;
  const openai =
    !chat && p.openai && endpointUsable(p.openai) && modelProtocolCovers(m, "openai")
      ? p.openai
      : null;
  if (!chat && !openai) return null;
  return {
    id: `${p.id}:${m.id}`,
    kind: "byok",
    name: p.name,
    baseUrl: (chat ?? openai!).base_url,
    model: m.id,
    // 回退 openai 端点时无 chat 附加字段 —— 取默认值(与内置条目同源)。
    reasoningModel: chat?.reasoning_model ?? "",
    thinking: chat ? chat.thinking !== "off" : defaultLLM.thinking,
    maxContextMessages:
      chat?.max_context_messages ?? defaultLLM.maxContextMessages,
    // 模型级三态声明原样投影(缺省 auto;Chat 能力闸读它压过查表)。
    vision: visionOf(m),
  };
}

/** 库 provider 列表 → Chat profile 列表(内置条目由调用方另行合成;
 *  每个 provider 的每个可聊天模型各产一条)。 */
export function providersToProfiles(providers: ModelProvider[]): ModelProfile[] {
  return providers.flatMap((p) =>
    p.models
      .map((m) => providerModelToProfile(p, m))
      .filter((x): x is ModelProfile => x !== null),
  );
}

/**
 * Chat profile → provider 的 chat 切片(不含 model —— v2 起模型在
 * `ProviderModel` 层,由 `profileToProvider` 放进 models)。thinking 布尔
 * 投影回字符串取值:true → "on"、false → "off"(ModelProfile 无 "auto"
 * 语义,不编造)。
 */
export function profileToChatEndpoint(p: ModelProfile): ChatEndpoint {
  return {
    base_url: p.baseUrl,
    reasoning_model: p.reasoningModel || null,
    thinking: p.thinking ? "on" : "off",
    max_context_messages: p.maxContextMessages,
  };
}

/**
 * Chat profile → 库 provider(仅 chat 切片 + 单模型)。用于把**还没上推
 * 到库**的旧 chat profile 以 provider 形状并回 `store.modelLibraryProviders`
 * (2026-09-10 R11:Settings 的列表数据源换成原始切片,未上推条目在列表里
 * 必须可见可删)。anthropic / openai 切片置 null —— 旧 profile 里没有这
 * 两份数据,不编造。id 暂为旧 profile id(m_…,内存态占位);`legacy_entry_id`
 * 定格为同一 id —— 上推落库(保存 / 一次性迁移,id 置空由 Rust 铸新
 * p_ id)后与镜像去重、网关 legacy 别名解析都靠它。
 */
export function profileToProvider(p: ModelProfile): ModelProvider {
  return {
    id: p.id,
    name: p.name || p.model,
    chat: profileToChatEndpoint(p),
    anthropic: null,
    openai: null,
    legacy_entry_id: p.id || null,
    models: [{ id: p.model, vision: p.vision ?? "auto", protocols: ["chat"] }],
  };
}

/** Chat profile id(`<provider_id>:<model_id>` 或旧式裸 id)→ provider
 *  段。keychain key 是 provider 级(`llm_api_key_<p_id>`),按 compound id
 *  的第一个冒号切(provider id 是 p_+8hex 不含 ":",模型 id 可含 ":")。 */
export function profileProviderId(profileId: string): string {
  const i = profileId.indexOf(":");
  return i === -1 ? profileId : profileId.slice(0, i);
}

/**
 * Chat profile id → **v2 compound** provider 段(Phase 3 Task 5,review I4):
 * 有冒号(库派生 profile,`<provider_id>:<model_id>`)→ provider id;
 * 无冒号(未上推的 legacy 裸 id)→ `undefined`。
 *
 * 与 `profileProviderId` 的区别:后者把裸 id 原样当 provider 段返回
 * (keychain 键推导需要),而 wire 上的 `provider_id` **不能**这么给 ——
 * 裸 legacy id 上 wire 会让 Rust 走库解析并报 `model_provider_not_found`。
 */
export function compoundProviderId(profileId: string): string | undefined {
  const cut = profileId.indexOf(":");
  return cut === -1 ? undefined : profileId.slice(0, cut);
}

/**
 * store 快照 → wire 用 `provider_id`(Phase 3 Task 5,review I4):active
 * profile 是 v2 compound id(`<provider_id>:<model_id>`)时给 provider 段;
 * 内置模式 / 非 byok / 裸 legacy id 一律 `undefined`(旧路径)。
 */
export function activeProfileProviderId(state: {
  llm: { provider: LlmProvider };
  modelProfiles: ModelProfile[];
  activeModelId: string;
}): string | undefined {
  if (isBuiltinProvider(state.llm.provider)) return undefined;
  const active = state.modelProfiles.find((p) => p.id === state.activeModelId);
  if (!active || active.kind !== "byok") return undefined;
  return compoundProviderId(active.id);
}

type ChatSelection = {
  activeModelId: string;
  removedChatModelId: string | null;
  modelProfiles: ModelProfile[];
};

/** 缺目录和显式移除都禁止使用残余的 llm 快照；恢复会话仍可读取。 */
export function isChatModelSelectionMissing(state: ChatSelection, modelId = state.activeModelId): boolean {
  return state.removedChatModelId === modelId ||
    (modelId !== "builtin" && !state.modelProfiles.some((profile) => profile.id === modelId));
}

export function chatModelSelectionError(state: ChatSelection, modelId = state.activeModelId) {
  return state.removedChatModelId === modelId
    ? "chat:validation.modelRemoved"
    : "chat:validation.modelUnavailable";
}

/**
 * 模型总览(2026-10-12 设置页重设计 Task 4;2026-10-16 Task 6 换 v2):
 * 绑定表 + 各 provider key 存在性。key 本体绝不出 Rust;key_present 只回
 * 布尔(与 Rust `entry_key_present` 契约一致,keychain 读失败按 false 计)。
 *
 * §17.2(2026-10-14)+ Task 6/7(2026-10-16):bindings 值 =
 * `{provider_id, model_id, via_gateway}`;`model_id: null` = legacy 载体
 * (v1→v2 迁移没能改写的残留,读路径会自愈);`via_gateway: null` = 未回填
 * 的老 binding(正常读路径已回填,容错兜底)。
 */
export interface BindingOverview {
  provider_id: string;
  model_id: string | null;
  via_gateway: boolean | null;
  /** 2026-10-19(全量目录 Task 13):codex「全局接管」开关(缺省 false;
   *  serde default,老绑定键不出现 = false)。 */
  global_takeover?: boolean;
  /** 2026-10-19(全量目录 Task 15):per-agent「只显示绑定模型」开关(缺省
   *  false)。Agents 网关卡片的 only-bound switch 初始态经本字段读取。 */
  only_bound_model?: boolean;
}

export interface ModelLibraryOverview {
  /** agent_id → 绑定(含 via_gateway 开关;只含 id 映射,不含密钥) */
  bindings: Record<string, BindingOverview>;
  /** provider_id → keychain 是否有非空 key(只回布尔) */
  key_present: Record<string, boolean>;
}

export function modelLibraryOverview(): Promise<ModelLibraryOverview> {
  return invoke<ModelLibraryOverview>("model_library_overview");
}

/**
 * BYOK 模型账号用量探测(2026-10-12 设置页重设计 Task 7;2026-10-16
 * Task 10 换 provider 级):Rust `model_usage_probe` 的返回镜像。
 * key 不出 Rust(Rust 侧按 provider id 从 keychain 读 `llm_api_key_<p_id>`);
 * host 不在 adapter 表 → status "unsupported"(零网络);探测失败语义编码在
 * status/error_kind/message 里(命令恒 resolve,不 reject)。
 */
export interface ModelUsageProbeResult {
  status: "ok" | "unsupported" | "error";
  kind?: "balance";
  balance?: number;
  used?: number;
  limit?: number;
  currency?: string;
  // "internal"(2026-10-12 F4):keychain 读取失败等本地故障 —— 与
  // auth(key 失效 401/403)分列,不染黄点,只在用量行显示。
  error_kind?: "auth" | "network" | "parse" | "internal";
  message?: string;
}

export function modelUsageProbe(providerId: string): Promise<ModelUsageProbeResult> {
  return invoke<ModelUsageProbeResult>("model_usage_probe", { providerId });
}
