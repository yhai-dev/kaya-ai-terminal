// 供应商目录(2026-10-16,模型供应商分层重构 Task 3)—— Rust
// `provider_catalog_list` 的 TS 镜像与读取包装。
//
// 单一事实源在 Rust(kaya-core catalog 模块:models.dev 蒸馏快照 + 本地
// overlay 的编译期内嵌合并视图)。目录是纯静态数据,不含任何 key / 凭证;
// 命令无参,恒成功。hidden 条目已被合并层过滤(wire 上 hidden 恒 false,
// 保留字段只为形状稳定)。

import { invoke } from "@tauri-apps/api/core";
import { useEffect, useSyncExternalStore } from "react";

/** 单协议端点(Rust `CatalogEndpointWire` 的镜像;wire 缺省不上 wire,
 *  仅 openai 族有意义,缺省按 "chat" 口径,与 modelLibrary 的 wireOf 一致)。 */
export interface CatalogEndpoint {
  base_url: string;
  wire?: string;
}

/** 三协议视图:chat(kaya 对话)/ anthropic(claude-code)/ openai
 *  (kimi-code / opencode / codex);缺省协议键不出现。 */
export interface CatalogEndpoints {
  chat?: CatalogEndpoint;
  anthropic?: CatalogEndpoint;
  openai?: CatalogEndpoint;
}

/** 目录模型(vision / thinking / 能力缺省 = 未知,键不出现)。
 *  `thinking`(2026-10-22)= 思考能力,蒸馏自 models.dev 的 `reasoning`;
 *  预设实例化时映射进库行的 `capabilities`("thinking")。
 *  `thinking_efforts`(2026-10-23)= 思考档位,蒸馏自 models.dev
 *  `reasoning_options` 的 effort 值(固定词表 minimal / low / medium /
 *  high / xhigh / max);键不出现 = 未知(不是「不支持档位」)。
 *  `input_modalities`(2026-10-23)= 输入模态,蒸馏自 models.dev
 *  `modalities.input`(text / image / audio / video / pdf);键不出现 =
 *  未知。`tool_use` 同理,只有 models.dev `tool_call === true` 才出现。
 *  `context_window` = 上下文窗口(tokens;2026-10-21 上下文窗口修复):
 *  蒸馏自 models.dev 的 `limit.context`,可被 overlay 的「按端点人工核实」
 *  值覆盖;缺省 = 未知(键不出现),下游回退各自的缺省常量。
 *  `max_output_tokens` = 输出上限(tokens;2026-10-21 review 阻塞修复):
 *  蒸馏自 `limit.output`,同口径;opencode 的 limit.output 是必填键,
 *  未知时下游回退保守缺省(绝不写 0)。 */
export interface CatalogModel {
  id: string;
  vision?: boolean;
  thinking?: boolean;
  thinking_efforts?: string[];
  input_modalities?: string[];
  tool_use?: boolean;
  context_window?: number;
  max_output_tokens?: number;
}

/** 供应商 OAuth 声明(Rust `CatalogOAuthWire` 的镜像,Phase 3 Task 1)。
 *  ⚠️ 只暴露 flow / coming —— client_id 与端点配置**绝不出 IPC**;前端
 *  不把目录配置当启动依据(启动走 Task 3 的 provider_oauth_start,Rust
 *  按 provider_id 重查目录)。coming=true(OpenAI / Anthropic)仅供置灰。 */
export interface CatalogOAuth {
  /** "device_code" | "browser_loopback" | "deep_link"。 */
  flow: string;
  /** true = 目录留位但不可启动。 */
  coming: boolean;
}

/** 供应商目录条目(Rust `CatalogProviderWire` 的逐字段 snake_case 镜像)。 */
export type UpstreamFlavor = "chatgpt_responses";

export interface CatalogContract {
  id: string;
  upstream_flavor: UpstreamFlavor;
}

let contractsCache: CatalogContract[] | null = null;
let contractsPromise: Promise<CatalogContract[]> | null = null;
export function providerCatalogContracts(): Promise<CatalogContract[]> {
  if (contractsCache !== null) return Promise.resolve(contractsCache);
  contractsPromise ??= invoke<CatalogContract[]>("provider_catalog_contracts")
    .then((rows) => {
      if (!Array.isArray(rows)) throw new Error("provider_catalog_contracts_invalid");
      contractsCache = rows;
      return rows;
    }).catch((error) => { contractsPromise = null; throw error; });
  return contractsPromise;
}
/** null 表示契约尚未知,不能据此允许 preset 进入内置 Chat。 */
export function cachedProviderContracts(): CatalogContract[] | null {
  return contractsCache;
}
function acceptCatalogContracts(list: CatalogProvider[]): void {
  contractsCache = list.flatMap((p) => p.upstream_flavor
    ? [{ id: p.id, upstream_flavor: p.upstream_flavor }] : []);
}

export interface CatalogProvider {
  upstream_flavor?: UpstreamFlavor;
  id: string;
  name: string;
  /** 协议族:"openai" | "anthropic"。 */
  family: string;
  /** family 主入口 base_url;custom 空白模板为 null。 */
  api: string | null;
  endpoints: CatalogEndpoints;
  models: CatalogModel[];
  /** 添加选择器排序键(小在前);蒸馏条目缺省(键不出现)。 */
  featured?: number;
  auth_kinds: string[];
  website?: string;
  /** OAuth 声明(Phase 3);无 oauth 声明的条目键不出现。 */
  oauth?: CatalogOAuth;
  hidden: boolean;
  /** overlay 预填的 provider 级自定义出站头(2026-10-20 批次一 §4.2);
   *  值可为 `$KAYA_SESSION_FINGERPRINT` 哨兵字面量(网关请求期求值);
   *  无预填的条目键不出现。 */
  extra_headers?: Record<string, string>;
}

/** 供应商目录全量快照(无参命令;纯内存读取,恒成功)。 */
export function providerCatalogList(): Promise<CatalogProvider[]> {
  return invoke<CatalogProvider[]>("provider_catalog_list");
}

// ─── 共享目录缓存(Phase 3 Task 4;2026-10-17)─────────────────────────
//
// 目录是纯静态编译期内嵌数据(进程内不变),模块级缓存一次即可。原先该
// 缓存私有在 PresetPicker.tsx;Phase 3 的 ProviderDetail 也要查目录条目
// (auth_kinds / oauth.flow / oauth.coming),提升到本模块共享 —— 两个
// 组件共用同一份快照与同一个在途 promise,不重复发 IPC。
let catalogCache: CatalogProvider[] | null = null;
let catalogPromise: Promise<CatalogProvider[]> | null = null;
const catalogListeners = new Set<() => void>();

function subscribeProviderCatalog(listener: () => void): () => void {
  catalogListeners.add(listener);
  return () => catalogListeners.delete(listener);
}

function notifyProviderCatalog(): void {
  for (const listener of catalogListeners) listener();
}

/** 读目录(命中缓存即回;失败不缓存,下次调用重试)。 */
export function loadProviderCatalog(): Promise<CatalogProvider[]> {
  if (catalogCache) return Promise.resolve(catalogCache);
  catalogPromise ??= providerCatalogList()
    .then((list) => {
      // 畸形返回与失败同为未知,不能缓存成已确认的空目录。
      if (!Array.isArray(list)) throw new Error("provider_catalog_invalid");
      catalogCache = list;
      acceptCatalogContracts(catalogCache);
      notifyProviderCatalog();
      return catalogCache;
    })
    .catch(() => {
      catalogPromise = null; // 失败不缓存,下次调用重试
      return [];
    });
  return catalogPromise;
}

/** 已缓存的目录快照(未载 → null;同步读,供渲染期判定)。 */
export function cachedProviderCatalog(): CatalogProvider[] | null {
  return catalogCache;
}

/** 组件共享同一份静态目录;冷缓存时加载,完成后订阅者自动重渲。 */
export function useProviderCatalog(enabled = true): CatalogProvider[] | null {
  const catalog = useSyncExternalStore(
    subscribeProviderCatalog,
    cachedProviderCatalog,
    cachedProviderCatalog,
  );
  useEffect(() => {
    if (enabled && catalog === null) void loadProviderCatalog();
  }, [catalog, enabled]);
  return catalog;
}

/** 测试专用:清空缓存(用例间隔离 —— 目录 mock 每个文件不同)。 */
export function __resetProviderCatalogCacheForTests(): void {
  catalogCache = null;
  catalogPromise = null;
  contractsCache = null;
  contractsPromise = null;
  notifyProviderCatalog();
}

/** 测试用:直接注入目录快照(避免每例都走 invoke mock)。 */
export function __setProviderCatalogCacheForTests(list: CatalogProvider[]): void {
  catalogCache = list;
  acceptCatalogContracts(list);
  catalogPromise = Promise.resolve(list);
  notifyProviderCatalog();
}
