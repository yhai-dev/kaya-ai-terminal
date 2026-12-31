// Phase 3 Task 4(2026-10-17)—— OAuth 状态易失缓存。
//
// 为什么是模块级易失 store(而非组件 state / zustand persist):
//   - `provider_oauth_status` 的六态里,`pending` 由 Rust 侧纯内存 flow
//     entry 派生、`expired` 是纯内存标记(重启即回到「已登录」外观)——
//     落 localStorage 会持久化一个与 Rust 真相对不上的第二份状态;
//   - 左栏状态点(ProviderList)与右栏状态卡(ProviderDetail)要读同一份;
//   - 仿 agentTaskState.ts 先例:模块级 Record + subscribers +
//     useSyncExternalStore,`__reset...ForTests` 做用例隔离。
//
// token 绝不进前端:本模块只存 `ProviderOAuthStatus`(状态 + user_code +
// verification_url + 固定哨兵),该 DTO 结构上就没有 token 字段。

import { useSyncExternalStore } from "react";
import { providerOauthStatus, type ProviderOAuthStatus } from "./providerOauth";

/** provider_id → 最近一次已知状态。记录整体替换,不就地改写。 */
let states: Record<string, ProviderOAuthStatus> = {};
let version = 0; // useSyncExternalStore 快照版本号
const subscribers = new Set<() => void>();
/** 每个 provider 的读取 / 显式动作代际;只允许最新代际覆盖缓存。 */
const statusGenerations = new Map<string, number>();

function nextStatusGeneration(providerId: string): number {
  const generation = (statusGenerations.get(providerId) ?? 0) + 1;
  statusGenerations.set(providerId, generation);
  return generation;
}

/** 登录 pending 期间的轮询间隔(与 Rust 侧 device flow 的最小 interval
 *  同量级;ProviderDetail 只在 pending 期间起 timer,落定即停)。 */
export const OAUTH_POLL_INTERVAL_MS = 2000;

function notify(): void {
  version++;
  for (const fn of Array.from(subscribers)) fn();
}

export function subscribeOAuthStates(fn: () => void): () => void {
  subscribers.add(fn);
  return () => {
    subscribers.delete(fn);
  };
}

/** React useSyncExternalStore 的 getSnapshot:必须返回稳定值。 */
export function oauthStatesVersion(): number {
  return version;
}

function writeOAuthStatus(status: ProviderOAuthStatus): void {
  states = { ...states, [status.provider_id]: status };
  notify();
}

/** 显式动作写入一条状态,并使此前发起的在途读取失效。 */
export function setOAuthStatus(status: ProviderOAuthStatus): void {
  nextStatusGeneration(status.provider_id);
  writeOAuthStatus(status);
}

/** 清掉某 provider 的缓存并使在途读取失效(退出登录后调用)。 */
export function clearOAuthStatus(providerId: string): void {
  nextStatusGeneration(providerId);
  if (!(providerId in states)) return;
  const next = { ...states };
  delete next[providerId];
  states = next;
  notify();
}

/**
 * 拉一次 `provider_oauth_status` 并写缓存。命令 reject / mock 返回非状态
 * 形状(旧版后端 / 测试)时保持现状返回 null —— 绝不把 undefined 落进缓存
 * (那会让状态卡把「未知」画成 idle)。同 provider 只接受最新请求的结果;
 * start / cancel / logout 等显式动作也会淘汰此前发起的读取。
 */
export async function refreshOAuthStatus(
  providerId: string,
): Promise<ProviderOAuthStatus | null> {
  const generation = nextStatusGeneration(providerId);
  try {
    const st = await providerOauthStatus(providerId);
    if (statusGenerations.get(providerId) !== generation) return null;
    if (!st || typeof st.state !== "string") return null;
    // 响应必须回指本次请求的 provider。错位响应若按响应 id 落缓存,会让
    // 订阅者重渲染而请求键仍缺失;按请求键落缓存又会挂到错误条目上。
    if (st.provider_id !== providerId) return null;
    writeOAuthStatus(st);
    return st;
  } catch {
    // provider 不存在 / 命令不可用:保守返回 null(调用方按未登录展示)。
    return null;
  }
}

/** 订阅全量状态表(ProviderList 逐行取用;壳侧刷新闸也用它做重算触发)。 */
export function useOAuthStates(): Record<string, ProviderOAuthStatus> {
  useSyncExternalStore(subscribeOAuthStates, oauthStatesVersion, oauthStatesVersion);
  return states;
}

/** 测试专用:清空缓存、代际与订阅(用例间隔离)。 */
export function __resetOAuthStatesForTests(): void {
  states = {};
  statusGenerations.clear();
  version++;
  subscribers.clear();
}
