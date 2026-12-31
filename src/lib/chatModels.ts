// src/lib/chatModels.ts
//
// 内置模型目录(model picker,2026-09-28;内置模型目录接口契约
// docs/kaya-chat-model-picker-requirement.md)。数据层:GET /chat/models
// 的登录态内缓存 + 失败退避 + 展示序 + 「隐藏选择器」判定。
//
// 硬约束(E4):/chat/models 与 /chat **共用同一个限流桶**(10/s burst
// 20,超限 429)—— 目录必须缓存(TTL ≥ 5min),失败指数退避,禁止
// 轮询、禁止每次打开面板都拉。picker 宁可短暂展示稍旧的缓存目录:模型
// 是否真生效最终由 POST /chat 的 400/403 兜底纠正(见 llmEventListener
// 的 builtin_model_rejected 分支)。
//
// 契约预警(E6 / R7 gateway facade):当前线上无计费账号 → 403(legacy
// 口径);若 inference-gateway 接管 /chat,同一语义会变「200 + 空数组」。
// 两种形态的并案判定收口在 pickerHidden() 一个函数里 —— gateway 切换
// 时只需重新确认该函数的两条分支。

import { create } from "zustand";
import { invoke } from "@tauri-apps/api/core";
import { useAuth } from "./auth";
import { useStore, isValidBuiltinModelId } from "./store";

// ─── wire 类型(与 src-tauri/src/chat_models_tauri.rs 一一对应)─────────────

export interface ChatModelEntry {
  id: string;
  display_name: string;
  provider: string;
  default: boolean;
  /** 服务端声明的视觉输入能力（缺省表示老服务端未下发，回退本地表）。 */
  supports_vision?: boolean;
  /** 服务端声明的深度思考能力（缺省按支持处理）。 */
  supports_reasoning?: boolean;
  /** 服务端声明的上下文窗口 token 上限。 */
  context_window?: number;
  /** 服务端声明的最大输出 token 上限。 */
  max_output_tokens?: number;
}

/** chat_models_list 的 status 字段(chat_models_tauri.rs::ChatModelsResponse)。 */
export type ChatModelsStatus =
  | "idle" // 从未拉过(本登录态内)
  | "ok"
  | "unauthorized" // 401(重放后仍 401)/ token 获取失败 → 登录态处理
  | "forbidden" // 403 无订阅(legacy 口径,E6)
  | "not_enabled" // 404 chat 未启用 → 功能不可用
  | "rate_limited" // 429(带 retry_after_secs)
  | "unavailable"; // 网络 / 5xx / 解析失败

interface ChatModelsResponseWire {
  status: Exclude<ChatModelsStatus, "idle">;
  models: ChatModelEntry[];
  retry_after_secs?: number;
}

// ─── 缓存 / 退避常量 ────────────────────────────────────────────────────────

/** 目录缓存 TTL(E4 建议 ≥5min;套餐变更的感知延迟由 POST /chat 的
 *  400/403 兜底纠正,见需求文档 §3.1)。 */
export const CHAT_MODELS_TTL_MS = 5 * 60 * 1000;
/** 失败退避:30s 起步,指数翻倍,封顶 10min(429 时以 Retry-After 为准,
 *  且不小于基础退避)。 */
export const CHAT_MODELS_BACKOFF_BASE_MS = 30_000;
export const CHAT_MODELS_BACKOFF_MAX_MS = 10 * 60 * 1000;

export function chatModelsBackoffMs(failures: number): number {
  const exp = CHAT_MODELS_BACKOFF_BASE_MS * 2 ** Math.max(0, failures - 1);
  return Math.min(exp, CHAT_MODELS_BACKOFF_MAX_MS);
}

// ─── store(会话级,不持久化:目录随套餐变化,不当静态常量缓存)──────────────

interface ChatModelsStore {
  status: ChatModelsStatus;
  /** 服务端原始顺序(id 字典序,E5)——展示序由 orderChatModels 决定。 */
  models: ChatModelEntry[];
  /** 上次拿到**确定性**响应(ok / unauthorized / forbidden / not_enabled)
   *  的时间戳;瞬时失败(rate_limited / unavailable)不推进它,由退避管。 */
  fetchedAt: number;
  /** 连续瞬时失败计数(退避指数)。 */
  failures: number;
  /** 退避窗口:该时间戳之前非 force 的 refresh 直接跳过。 */
  nextRetryAt: number;
  /**
   * 拉目录。默认 TTL + 退避双闸;force = 绕过双闸立刻拉一次(权益建立 /
   * 刷新、内置模型挂起待发图片、POST /chat model 400/403 回退后的即时
   * 刷新用)。非 force 并发去重:同代在途请求未完成时后来的调用共享同一 promise;
   * force 发起新请求并凭 inFlightToken 接管旧在途。
   */
  refresh: (force?: boolean) => Promise<void>;
}

let inFlight: Promise<void> | null = null;
/** 在途请求发起时的单调代际号;代际变化后旧在途既不复用也不写回。 */
let inFlightGeneration: number | null = null;
/** 当前在途请求的收尾凭据:更晚的请求接管后,旧请求不得清空它。 */
let inFlightToken: object | null = null;

type AuthSnapshot = ReturnType<typeof useAuth.getState>["snapshot"];

/**
 * 权益快照的语义签名。`useAuth.setState` 会为同一次权益结果同时收到
 * Tauri 事件和 invoke 回执(两份对象、同一内容):只按引用判断会把一次
 * 刷新放大成多次目录请求并让先发请求的成功结果作废。`verified_at` 参与
 * 签名 —— 每次真实 auth_check 会推进它,所以手动刷新即使权益没变仍会
 * 刷新一次目录;事件与回执来自同一份 Rust snapshot,该字段相同,只认一次。
 */
function chatModelsAuthSignature(snapshot: AuthSnapshot): string {
  if (!snapshot) return "";
  return JSON.stringify([
    snapshot.user_id,
    snapshot.provider,
    snapshot.plan,
    snapshot.status,
    snapshot.has_access,
    snapshot.trial_started_at,
    snapshot.trial_expires_at,
    snapshot.subscription_expires_at,
    snapshot.verified_at,
  ]);
}

/** 目录所属的账号/权益范围:只换对象或 verified_at 不变它,切换付费账号会变。 */
function chatModelsCatalogScope(snapshot: AuthSnapshot): string {
  if (!snapshot) return "";
  return JSON.stringify([
    snapshot.user_id,
    snapshot.provider,
    snapshot.plan,
    snapshot.status,
    snapshot.has_access,
    snapshot.trial_started_at,
    snapshot.trial_expires_at,
    snapshot.subscription_expires_at,
  ]);
}

/**
 * 单调代际号:只增不减。任何 snapshot 对象替换(账号切换、登出、套餐 /
 * 权限 / 到期时间变化)都会 +1 —— 值签名会被 A→B→A 回绕骗过(ABA),单调
 * 号不会。只认真实权益签名变化(不看对象引用),事件与 IPC 回执的同一份
 * 内容不会互相作废。回包写回必须同时满足「代际未变」与「仍是当前在途
 * 的所有者」。
 */
let authGeneration = 0;
let lastAuthSignature = chatModelsAuthSignature(useAuth.getState().snapshot);

// 模块级订阅:即使 `watchChatModelsAuth` 尚未安装,任何 snapshot 替换也会
// 推进代际(测试与动态 import 时序下同样生效)。
useAuth.subscribe((state) => {
  const next = chatModelsAuthSignature(state.snapshot);
  if (next === lastAuthSignature) return;
  lastAuthSignature = next;
  authGeneration += 1;
});

function currentAuthGeneration(): number {
  return authGeneration;
}

export const useChatModels = create<ChatModelsStore>((set, get) => ({
  status: "idle",
  models: [],
  fetchedAt: 0,
  failures: 0,
  nextRetryAt: 0,
  refresh: (force = false) => {
    const now = Date.now();
    const s = get();
    if (!force) {
      // TTL 闸:确定性响应还新鲜就不拉(禁「每次开面板都拉」)。
      if (s.status !== "idle" && now - s.fetchedAt < CHAT_MODELS_TTL_MS) return Promise.resolve();
      // 退避闸:瞬时失败后的冷却期内不拉。
      if (now < s.nextRetryAt) return Promise.resolve();
    }
    const generation = currentAuthGeneration();
    // 同代并发去重;代际已变则不复用旧在途(强刷必须拿到变化之后的目录,
    // 且不复用已发起的旧在途)。
    if (!force && inFlight && inFlightGeneration === generation) return inFlight;
    const token = { generation };
    const request: Promise<void> = (async () => {
      try {
        const resp = await invoke<ChatModelsResponseWire>("chat_models_list");
        // 迟到回包:代际已变或已被更晚的请求接管,答案作废,绝不写回当前缓存。
        if (currentAuthGeneration() !== generation || inFlightToken !== token) return;
        switch (resp.status) {
          case "ok":
            set({
              status: "ok",
              models: (Array.isArray(resp.models) ? resp.models : [])
                .map((m) => ({ ...m, id: typeof m?.id === "string" ? m.id.trim() : "" }))
                .filter((m) => isValidBuiltinModelId(m.id)),
              fetchedAt: Date.now(),
              failures: 0,
              nextRetryAt: 0,
            });
            break;
          case "unauthorized":
          case "forbidden":
          case "not_enabled":
            // 确定性状态:不重复拉(TTL 闸管),目录清空。退避窗口一并
            // 清零 —— 拿到确定性答案后残留的 nextRetryAt 会在 TTL 过期
            // 后白挡一次 refresh(review round-1 Minor)。
            set({
              status: resp.status,
              models: [],
              fetchedAt: Date.now(),
              failures: 0,
              nextRetryAt: 0,
            });
            break;
          case "rate_limited": {
            const failures = get().failures + 1;
            const retryAfterMs = (resp.retry_after_secs ?? 0) * 1000;
            set({
              status: "rate_limited",
              failures,
              nextRetryAt: Date.now() + Math.max(retryAfterMs, chatModelsBackoffMs(failures)),
            });
            break;
          }
          case "unavailable": {
            const failures = get().failures + 1;
            set({
              status: "unavailable",
              failures,
              nextRetryAt: Date.now() + chatModelsBackoffMs(failures),
            });
            break;
          }
        }
      } catch {
        if (currentAuthGeneration() !== generation || inFlightToken !== token) return;
        // invoke 本身 reject(结构性问题):按瞬时失败退避,不留死目录。
        const failures = get().failures + 1;
        set({
          status: "unavailable",
          failures,
          nextRetryAt: Date.now() + chatModelsBackoffMs(failures),
        });
      } finally {
        // 只有当前在途才收尾:更晚的请求可能已接管。
        if (inFlightToken === token) {
          inFlight = null;
          inFlightGeneration = null;
          inFlightToken = null;
        }
      }
    })();
    inFlight = request;
    inFlightGeneration = generation;
    inFlightToken = token;
    return request;
  },
}));

// ─── 展示序与判定(纯函数)─────────────────────────────────────────────────

/**
 * 展示顺序(E5):服务端按 id 字典序返回、default 不保证首位 —— 客户端
 * 自定:default 条目最前,其余按 display_name。「跟随默认」是 UI 伪条目
 * (picker 固定在列表首项),不在本函数职责内。
 */
export function orderChatModels(models: ChatModelEntry[]): ChatModelEntry[] {
  return [...models].sort((a, b) => {
    if (a.default !== b.default) return a.default ? -1 : 1;
    return a.display_name.localeCompare(b.display_name);
  });
}

/**
 * 「隐藏选择器」判定(需求文档 §3.3 + E6):
 * - idle(还没拉过):先不显示,避免闪烁;
 * - not_enabled(404)/ forbidden(403 无订阅,legacy 口径)/ unauthorized:
 *   等同功能未启用;
 * - ok 但空数组:目录为空 → 隐藏。**E6 预警**:R7 gateway 接管 /chat 后,
 *   无计费账号会从 403 变成这里的空数组 —— 两条分支已在同一函数并案,
 *   gateway 切换时只需复核本函数口径。
 * - rate_limited / unavailable(瞬时失败):有陈旧缓存就继续显示旧目录
 *   (模型生效与否由 POST /chat 400/403 兜底),没有缓存才隐藏。
 */
export function pickerHidden(status: ChatModelsStatus, models: ChatModelEntry[]): boolean {
  switch (status) {
    case "ok":
      return models.length === 0;
    case "rate_limited":
    case "unavailable":
      return models.length === 0;
    case "idle":
    case "unauthorized":
    case "forbidden":
    case "not_enabled":
      return true;
  }
}

/** 当前选择的展示名:跟随默认 → null(由 UI 用 i18n 文案);显式选择 →
 *  entry.display_name;选择已不在目录里(缓存过期窗口)→ 回退显示 id
 *  本身(POST /chat 的 400 兜底会随后清掉它)。 */
export function selectionDisplayName(
  models: ChatModelEntry[],
  selectedId: string,
): string | null {
  if (!selectedId) return null;
  return models.find((m) => m.id === selectedId)?.display_name ?? selectedId;
}

// ─── thinking 能力静态清单(E1,需求文档 §3.5)──────────────────────────────

/**
 * 不支持 thinking 的内置模型本地兜底清单。优先于服务端 `/chat/models`
 * 的 `supports_reasoning`:`thinking_enabled` 会被服务端原样透传上游,
 * 上游不支持时可能直接 400 —— deploy 侧临时上线未标注 `supports_reasoning: false`
 * 的模型时可用本清单紧急屏蔽;服务端已下发 `supports_reasoning` 的模型由
 * `builtinModelSupportsThinking` 自动联动。当前清单为空。
 */
export const BUILTIN_MODELS_NO_THINKING: ReadonlySet<string> = new Set<string>([
  // 示例形态(暂未启用):"some-model-without-thinking",
]);

/** 内置模型是否支持 thinking 开关。
 *  优先级：静态黑名单 → 服务端 `/chat/models` 的 `supports_reasoning` → 默认 true。
 *  「跟随默认」（空 id）按目录中 `default: true` 条目的 `supports_reasoning` 判定；
 *  未拉到目录或服务端未下发该字段时按支持处理。 */
export function builtinModelSupportsThinking(
  modelId: string,
  models?: readonly ChatModelEntry[],
): boolean {
  const trimmed = modelId.trim();
  if (trimmed && BUILTIN_MODELS_NO_THINKING.has(trimmed)) return false;
  if (models && models.length > 0) {
    const entry = trimmed
      ? models.find((m) => m.id === trimmed)
      : models.find((m) => m.default);
    if (typeof entry?.supports_reasoning === "boolean") {
      return entry.supports_reasoning;
    }
  }
  return true;
}

// ─── 登录态联动(需求文档 §3.1 拉取时机①)─────────────────────────────────

/**
 * 登录态建立/恢复(无付费权限 → 有)后拉一次目录;权限丢失(登出 /
 * 到期)→ 清缓存回 idle(选择器随之隐藏,不留死目录)。
 * 权益刷新成功与当前激活的是内置模型还是 BYOK 模型库模型无关:选择器
 * 始终同时展示内置模型分组,权限刷新后同步刷新一次目录。
 * 安装点:App.tsx boot(auth init 之后,与 watchChannelAuthRecovery 同
 * 区块);返回 cleanup。
 */
export function watchChatModelsAuth(): () => void {
  const isBuiltin = () => useStore.getState().llm.provider === "yunhou";
  const unsub = useAuth.subscribe((state, prev) => {
    // 只认真实权益变化:同一次 check 的 Tauri 事件和 invoke 回执同内容,
    // 第二次写回不得再强刷(否则一次手动刷新会打三次目录)。模块级订阅
    // 同步推进单调代际:旧在途回包被代际丢弃,不因值回绕而复活。
    if (chatModelsAuthSignature(state.snapshot) === chatModelsAuthSignature(prev.snapshot)) return;
    const hasAccess = state.snapshot?.has_access === true;
    if (hasAccess) {
      // 换到另一个付费账号时,旧账号的已缓存目录绝不能被新账号沿用。
      // 同一账号的 verified_at 更新只是常规刷新,保留旧目录避免闪空。
      if (chatModelsCatalogScope(state.snapshot) !== chatModelsCatalogScope(prev.snapshot)) {
        useChatModels.setState({
          status: "idle",
          models: [],
          fetchedAt: 0,
          failures: 0,
          nextRetryAt: 0,
        });
      }
      // 权限获得瞬间正是缓存答案最可能过期的时候(刚升级的账号,TTL
      // 内可能还缓存着旧的 forbidden 确定性响应)—— 绕过 TTL/退避闸
      // 强刷一次(v2.5.0 review Minor:非 force 会被 TTL 吞掉,picker
      // 要多等一个 TTL 才出现)。
      void useChatModels.getState().refresh(true);
    } else {
      // 失权:清掉旧目录 —— 否则切回内置时 TTL 内仍会命中旧权益的缓存。
      useChatModels.setState({
        status: "idle",
        models: [],
        fetchedAt: 0,
        failures: 0,
        nextRetryAt: 0,
      });
    }
  });
  // boot 时已登录(auth init 先于本订阅安装完成):直接拉一次。
  if (useAuth.getState().snapshot?.has_access === true && isBuiltin()) {
    void useChatModels.getState().refresh();
  }
  return unsub;
}
