// 模型网关 Phase 1(T9,2026-10-13):gateway_* 六命令的 TS 包装。
// 设计:docs/superpowers/specs/2026-10-13-model-gateway-design.md
// 网关自成体系,不塞进 tauri.ts(AGENTS.md 惯例是「LLM 命令 llmClient.ts,
// 其余 tauri.ts」,但 §15.6 的网关 Settings 区块只消费本模块)。
//
// wire 纪律(与 Rust gateway_tauri.rs 双端锁定,tauri-wrappers.test.ts
// 有回归测试):
// - 全部走 `{ args: {...} }` 双包装,内层字段 snake_case;
// - GatewayStatusWire 的 snake_case 键原样透出,TS interface 与 Rust
//   字段一一对应(snake_case 保留,前端惯例见 modelLibraryOverview)。

import { invoke } from "@tauri-apps/api/core";

export interface GatewayStatus {
  enabled: boolean;
  app_enabled?: boolean;
  running: boolean;
  port: number | null;
  /** owner 被活着的异 variant 持有(§14.5:开关置灰 + tooltip)。 */
  blocked_by: string | null;
  claude_direct: boolean;
  strict_unknown: boolean;
  /** 网关独立脱敏档位(2026-10-22 解耦:不再跟随聊天档 store.scrubLevel;
   *  SettingsGateway select 的数据源与回显)。 */
  scrub_level: GatewayScrubLevel;
  tokenized_requests: number;
  warned_events: number;
  /** 未知路径 strict 403 拒绝 + 实际透传;不含 ChatGPT 路径闸 400。 */
  unknown_paths: number;
  /** §19(2026-10-14):内存快照的全量目录(面板「网关内可切换模型」
   *  清单);网关未在本进程监听 → 空数组。 */
  catalog: GatewayCatalogRow[];
  /** 2026-10-20(批次一 Task 5,spec §5.2):投影诊断 —— agent_id → 该
   *  agent 协议下被排除的 (provider, model) 与原因(snake_case reason)。
   *  Agents 详情页「模型网关」卡警示行 + SettingsModels 详情「接入状态」
   *  区的数据源;未运行 / 首轮 sync 未跑 → 空数组。 */
  projection_diag: AgentProjectionDiag[];
  /** 2026-10-20(批次一 §6.1):流式 idle 看门狗中止次数 —— 上游帧间隔超
   *  上限即中止读取并发协议终结信号(替代 agent 无限挂死)。纯计数。 */
  upstream_timeouts: number;
  /** 2026-10-20(批次一 §6.2):流中途断流次数 —— 同样发协议终结信号,
   *  不再裸截断。纯计数。 */
  upstream_stream_errors: number;
}

/** 2026-10-20(批次一 Task 5):单 agent 投影诊断。
 *  reason 字符串与 Rust `ProjectionExclusionReason` 的 snake_case 一一对应:
 *  credential_not_ready | no_protocol_slice | protocol_not_covered | model_disabled。
 *
 *  2026-10-21(批次一 final fix wave · review I1):`authoritative` = 本次
 *  诊断的**凭据判定是否权威**。false = 凭据状态**未知**(网关未运行 /
 *  快照不可用)—— 此时诊断**不含任何凭据结论**(不记
 *  `credential_not_ready`),消费方**不得**把「没记排除」读成「已接入」,
 *  也不得渲染「凭据未就绪」。 */
export interface AgentProjectionDiag {
  agent_id: string;
  included: number;
  /** 各供应商实际入选模型数;旧响应缺字段时不推断接入。 */
  included_by_provider?: Record<string, number>;
  excluded: ProjectionExclusion[];
  authoritative: boolean;
}

/** 2026-10-20(批次一 Task 5):单条排除记录(provider × model × reason)。
 *  模型 id 属配置元数据,可携带;零 key 零端点值。 */
export interface ProjectionExclusion {
  provider_id: string;
  provider_name: string;
  model_id: string;
  reason:
    | "credential_not_ready"
    | "no_protocol_slice"
    | "protocol_not_covered"
    | "model_disabled";
}

/** §19:目录行(GatewayCatalogRowWire 的 TS 镜像,snake_case 保留)。
 *  2026-10-16(Task 9):行 = provider × 模型,身份键 provider_id + model_id。
 *  2026-10-19(全量目录 Task 15,decision 2):16 字段全量镜像 —— alias /
 *  openai_chat / openai_responses / enabled / credential_ready(只回布尔,
 *  绝不回 key)/ context_window / max_output_tokens / vision / source /
 *  adapter("responses_to_chat" | "chat_to_responses" |
 *  "anthropic_to_responses" | null);`enabled` 实际恒定 true,行可用性
 *  由库合并侧推导(见 modelStatus.mergeGatewayCatalog)。
 *  2026-10-22:+ `thinking`(Rust `model_supports_thinking` 单一推导:
 *  用户显式声明 > `capabilities` 声明 > 目录 reasoning 蒸馏;前端据此
 *  渲染「思考」徽标,前端不自行推导)。 */
export interface GatewayCatalogRow {
  provider_id: string;
  model_id: string;
  provider_name: string;
  display_name: string;
  /** `kaya/<别名段>` 全形状(slug → legacy_entry_id → provider_id 回退)。 */
  alias: string;
  /** anthropic / openai **族**切片是否可用(按 agent 族过滤的兼容字段)。 */
  anthropic: boolean;
  openai: boolean;
  openai_chat: boolean;
  openai_responses: boolean;
  /** 是否透传相应原生子路径，由实际网关快照决定。 */
  responses_compact_passthrough?: boolean;
  anthropic_count_tokens_passthrough?: boolean;
  enabled: boolean;
  credential_ready: boolean;
  context_window: number | null;
  max_output_tokens: number | null;
  vision: boolean;
  /** 思考能力(models.dev reasoning ∪ 库 capabilities 显式声明)。 */
  thinking: boolean;
  /** "auto" | "manual"(库侧 ProviderModel.source)。 */
  source: string;
  /** 适配徽标(单值;一行多协议时取 Protocol 序首个带适配的切片):
   *  "responses_to_chat" = Responses 切片由 Chat 上游适配而来;
   *  "chat_to_responses" / "anthropic_to_responses" = ChatGPT 订阅的反向
   *  适配(Chat / Anthropic 入站 → Responses 上游,2026-10-27)。 */
  adapter: string | null;
  /** 新网关快照提供全部适配形态，旧快照仅提供 adapter。 */
  adapters?: string[];
}

export interface TokenMapEntry {
  truth: string;
  token: string;
}

/** 前端 scrub 档位名(与 store.scrubLevel 同取值集合)。 */
export type GatewayScrubLevel = "strict" | "balanced" | "aggressive";

/** 别名用法文档:网关 400 错误体 `docs_url` 的同一条链(Rust 单一来源:
 *  crates/kaya-core/src/gateway/server.rs 的 GATEWAY_ALIAS_DOC_URL,
 *  2026-10-19 Task 5;改 URL 必须两侧同步)。Settings → 网关的目录说明
 *  区块上屏,引导 400 用户改填 kaya/<别名> 模型。 */
export const GATEWAY_ALIAS_DOC_URL =
  "https://www.yunhouai.com/docs/kaya/model-gateway";

export function gatewayGetStatus(): Promise<GatewayStatus> {
  return invoke("gateway_get_status");
}

/**
 * 启停网关。enable 被异 variant 持有时 reject 的 error 串带
 * `gateway_owner_blocked:<variant>` sentinel 前缀(UI 按前缀本地化,
 * 同 agents 错误 sentinel 惯例)。
 */
export function gatewaySetEnabled(enabled: boolean): Promise<GatewayStatus> {
  return invoke("gateway_set_enabled", { args: { enabled } });
}

/** 只传要改的 flag;undefined 字段不进 payload(serde 缺省 = 不变更)。
 *  `stream_idle_timeout_secs`(2026-10-20 批次一 §6.1)范围 10..=3600,
 *  越界 Rust 侧返回 `gateway_invalid_idle_timeout` 哨兵,不落盘。 */
export function gatewaySetFlags(flags: {
  external_access?: boolean;
  claude_direct?: boolean;
  strict_unknown?: boolean;
  stream_idle_timeout_secs?: number;
}): Promise<GatewayStatus> {
  const args: Record<string, boolean | number> = {};
  if (flags.external_access !== undefined) args.external_access = flags.external_access;
  if (flags.claude_direct !== undefined) args.claude_direct = flags.claude_direct;
  if (flags.strict_unknown !== undefined) args.strict_unknown = flags.strict_unknown;
  if (flags.stream_idle_timeout_secs !== undefined)
    args.stream_idle_timeout_secs = flags.stream_idle_timeout_secs;
  return invoke("gateway_set_flags", { args });
}

/** 用户令牌表(§14.4,用户主动创建的数据)读写,不经 localStorage。 */
export function gatewayTokenMapGet(): Promise<TokenMapEntry[]> {
  return invoke("gateway_token_map_get");
}

export function gatewayTokenMapSet(entries: TokenMapEntry[]): Promise<void> {
  return invoke("gateway_token_map_set", { args: { entries } });
}

/** 网关独立脱敏档位(2026-10-22 解耦):SettingsGateway select 直改,
 *  快照随之换档;与聊天工具输出的 store.scrubLevel(默认 aggressive,通用页可调)无关。 */
export function gatewaySetScrubLevel(level: GatewayScrubLevel): Promise<void> {
  return invoke("gateway_set_scrub_level", { args: { level } });
}

/** §16-E4:令牌 alphabet(与 Rust validate_token_map 同口径,单行只是
 *  alphabet 不含换行的自然结果)。 */
export const GATEWAY_TOKEN_RE = /^[A-Za-z0-9._@-]+$/;

/**
 * 用户令牌表保存前的前端校验(与 Rust validate_token_map 同口径):truth
 * trim 后非空且不跨行,token 匹配 alphabet。合法时返回 trim 后的待提交
 * 数组(可直接喂 gatewayTokenMapSet),非法返回 null —— 前端拦截不让
 * Rust 的裸错误串上 toast。
 */
export function validateTokenMapEntries(
  entries: TokenMapEntry[],
): TokenMapEntry[] | null {
  const out: TokenMapEntry[] = [];
  for (const e of entries) {
    const truth = e.truth.trim();
    if (truth.length === 0 || /[\r\n]/.test(truth)) return null;
    if (!GATEWAY_TOKEN_RE.test(e.token)) return null;
    out.push({ truth, token: e.token });
  }
  return out;
}
