// IM channel(2026-08-21 Task 8,spec: docs/superpowers/specs/2026-08-21-im-channels-design.md)
// 的 Tauri 命令包装。Rust 侧契约在 src-tauri/src/channel_tauri.rs(Task 7):
//
//   - channel_start:args 是 `ChannelStartArgs`(snake_case 无 rename_all),
//     invoke 参数按仓约定包成 `{ args: {...} }`;secret 不经前端传 ——
//     Rust 按 kind 自取 keychain(channel_feishu_app_secret /
//     channel_wecom_secret / channel_slack_bot_token [+ slack 专属的
//     channel_slack_app_token],src/lib/secrets.ts 常量对应)。
//   - channel_stop / channel_status:无业务参数(Rust 签名只有 managed
//     State),invoke 只传命令名。
//
// 门禁(2026-11-09 收敛为「登录 + 两类付费来源」):
//   - channel_start 先过**登录门** require_login —— BYOK / Ollama /
//     自有 OAuth 登录即全功能(订阅 expired / cancelled 不影响);
//   - **仅内置 yunhou 路由**(api_key 空且无 provider_id)再过
//     require_paid_access("builtin_chat");IM 内置回合直连 run_chat_loop,
//     不经过 llm_chat 入口的内置付费门,客户端这道硬门不能缺失。
//   - channel_set_coding_mode:**开启**只需登录,关闭永远放行(fail-safe)。
//
// wire format snake_case;回归测试在 src/lib/__tests__/tauri-wrappers.test.ts。

import { invoke } from "@tauri-apps/api/core";
import type { QueueSnapshotItem } from "./llmClient";
import { useStore } from "./store";
import { entitlementFriendlyText, isEntitlementError, snapshotHasPaidAccess, useAuth } from "./auth";
import { isBuiltinProvider } from "./builtinProvider";
import { activeProfileProviderId } from "./modelLibrary";
import { i18next } from "./i18n";
import { localizeChatError } from "./agentErrors";
import { showToast } from "./toast";

/** 渠道类型:飞书 / 企业微信 / Slack(2026-09-20)。 */
export type ChannelKind = "feishu" | "wecom" | "slack";

/** `channel_start` 入参 —— 与 Rust `ChannelStartArgs` 字段逐字对齐。 */
export interface ChannelStartParams {
  kind: ChannelKind;
  /** 飞书 App ID / 企微 BotID(kind 决定语义,Rust 同名字段复用);
   *  slack 无此概念,传空串(Rust 侧忽略,凭据走 keychain)。 */
  app_id: string;
  /** 准入 allowlist(飞书 open_id「ou_」前缀 / 企微 userid),非空强制。 */
  allowlist: string[];
  model: string;
  reasoning_model: string | null;
  thinking_enabled: boolean;
  /** BYOK;空串 = 用内置 yunhou(Rust 侧走 JWT refresher)。
   *  Phase 3 Task 5:provider_id 存在时本字段与 base_url 一律省略
   *  (Rust 侧同样忽略)。 */
  api_key?: string;
  base_url?: string;
  /** 统一模型库 provider id(Phase 3 Task 5):active profile 是 v2
   *  `<provider_id>:<model_id>` 编码时携带(Rust 走统一 resolver:库解析
   *  endpoint + 凭据;wire 的 api_key / base_url 被忽略)。undefined =
   *  旧路径逐字不变。 */
  provider_id?: string;
  /** "zh-CN" | "en"(其余值 Rust 兜底 ZhCn)。 */
  locale: string;
  /** coding 模式总闸(2026-08-22 镜像对齐):true = IM turn 注册
   * terminal_write。channel_start 时作共享标志初值;此后运行中由
   * channel_set_coding_mode 即时扳动,下一 IM turn 生效(serde default
   * false,fail closed)。 */
  coding_mode: boolean;
  /** 桌面 → 飞书镜像开关(2026-08-22 镜像对齐 P1);Rust 侧 serde default
   *  false,前端总是显式传。 */
  mirror_enabled: boolean;
}

/** `channel_status` 出参 —— 与 Rust `ChannelStatusPayload` 对齐。 */
export interface ChannelStatus {
  running: boolean;
  kind: string | null;
  last_error: string | null;
  /** 镜像目标 chat 是否已知(B1,2026-08-26):false 且 running 时
   *  镜像开关虽开但不会生效(等第一条准入通过的 IM 入站消息建立绑定)。 */
  mirror_target: boolean;
  /** 飞书 WS 接收侧活性快照(2026-09-06,任务 8):最近一帧 / 最近一次
   *  入站消息的 unix 秒;null = 尚无(wecom 无此观测)。Rust 恒序列化。 */
  last_frame_at: number | null;
  last_inbound_at: number | null;
  /** 进程级累计的非准入(allowlist 外)消息丢弃计数(消息 + 不支持类型
   *  两路)—— 「渠道在跑但陌生人消息没反应」的量化观测。 */
  dropped_not_allowlisted: number;
}

/** 启动一个 IM channel 实例(重复 start 由 Rust 隐式 stop 旧实例)。 */
export async function channelStart(args: ChannelStartParams): Promise<void> {
  return invoke<void>("channel_start", { args });
}

/** 停止当前实例(无实例时幂等)。 */
export async function channelStop(): Promise<void> {
  return invoke<void>("channel_stop");
}

/** 查询当前实例状态(running / kind / last_error / mirror_target)。 */
export async function channelStatus(): Promise<ChannelStatus> {
  return invoke<ChannelStatus>("channel_status");
}

// ─── 任务清单快照同步(2026-08-22 Task 3)─────────────────────────────────

/** 任务清单快照同步 —— 与 Rust `SyncTasksArgs` 对齐。
 *  2026-09-21 跨 Agent ToDoList(v50 重设计):folder 投影恢复
 *  (只投影文件夹名字,未分组不带 folder 键)。 */
export interface TaskSnapshotItem {
  title: string;
  completed: boolean;
  in_progress: boolean;
  folder?: string;
}

export async function channelSyncTasks(tasks: TaskSnapshotItem[]): Promise<void> {
  return invoke<void>("channel_sync_tasks", { args: { tasks } });
}

// ─── 跨 Agent ToDoList 快照同步(v2.4.0,2026-09-23,Task 9)────────────────
//
// Rust 契约(src-tauri/src/channel_tauri.rs::SyncTodosArgs / Task 8):
// channel_sync_todos 入参 `{ todos: Vec<QueueItem> }`(`{ args: {...} }`
// 双包装,字段名 `todos`;`#[serde(default)]` 兜底空 payload → 空表)。
// wire 条目类型与 task_queue 工具同源 —— TS 镜像复用 llmClient.ts 的
// QueueSnapshotItem;调用方(llm.ts startTaskSnapshotSync)用
// queueSnapshotItems 投影 store.todoList,与 runAgent 的 queue_snapshot
// 同口径。

/** todoList 快照推送:IM turn 态势块「待办 N 条」的数据源。 */
export async function channelSyncTodos(todos: QueueSnapshotItem[]): Promise<void> {
  return invoke<void>("channel_sync_todos", { args: { todos } });
}

// ─── 飞书镜像开关(2026-08-22 镜像对齐 P1,Task 8)─────────────────────────
//
// Rust 契约(src-tauri/src/channel_tauri.rs):channel_set_mirror 入参
// `{ enabled: bool }`(snake_case,enabled 必填),运行中扳动即时生效
// (下一 turn);未运行时由下次 channel_start 的 mirror_enabled 传入。

/** 运行中切换桌面 → 飞书镜像开关。 */
export async function channelSetMirror(enabled: boolean): Promise<void> {
  return invoke<void>("channel_set_mirror", { args: { enabled } });
}

// ─── coding 总闸实时同步(2026-08-22 一致性修复)───────────────────────────
//
// Rust 契约(src-tauri/src/channel_tauri.rs):channel_set_coding_mode 入参
// `{ enabled: bool }`;运行中扳动下一 IM turn 生效,未运行时仅更新 Rust 侧
// 标志(下次 channel_start 仍以 args.coding_mode 重置为准)。

/** 桌面 coding 开关 → 渠道侧同步(两个切换入口统一经 codingMode.ts 的
 *  syncChannelCodingMode 调用,本包装只做 wire)。 */
export async function channelSetCodingMode(enabled: boolean): Promise<void> {
  return invoke<void>("channel_set_coding_mode", { args: { enabled } });
}

// ─── 飞书扫码即连(2026-08-22 Task 11)────────────────────────────────────
//
// Rust 契约(src-tauri/src/channel_tauri.rs):begin 返回二维码 URL;
// status 由后台 poll task 更新。成功时 App Secret 已由 Rust 写 Keychain
// ("channel_feishu_app_secret"),**绝不出现在任何返回值里**。

/** `channel_provision_feishu_start` 出参 —— 与 Rust ProvisionStartPayload 对齐。 */
export interface ProvisionStartResult {
  verification_url: string;
}

/** provision 状态:idle(从未发起)/ pending / done / error。 */
export type ProvisionState = "idle" | "pending" | "done" | "error";

/** `channel_provision_feishu_status` 出参 —— 与 Rust ProvisionStatusPayload 对齐。 */
export interface ProvisionFeishuStatus {
  state: ProvisionState;
  app_id?: string | null;
  open_id?: string | null;
  error?: string | null;
}

/** 发起飞书应用注册,拿到二维码 URL(Rust 侧同时开始后台轮询)。 */
export async function channelProvisionFeishuStart(): Promise<ProvisionStartResult> {
  return invoke<ProvisionStartResult>("channel_provision_feishu_start");
}

/** 查询扫码接入状态(前端 2s 轮询)。 */
export async function channelProvisionFeishuStatus(): Promise<ProvisionFeishuStatus> {
  return invoke<ProvisionFeishuStatus>("channel_provision_feishu_status");
}

// ─── 渠道启动装配(Settings 按钮 / boot 自动拉起共用,2026-08-22)──────────

/**
 * 从 zustand store 装配 ChannelStartParams 并拉起渠道。配置不齐
 * (appId/botId 空、allowlist 空)返回 false 且不发起 invoke —— boot
 * 自动拉起路径据此静默跳过半配置用户;invoke 失败向上抛,呈现方式由
 * 调用方决定(Settings toast / boot toast + app_log)。
 */
export async function startChannelFromStore(): Promise<boolean> {
  const s = useStore.getState();
  // slack(2026-09-20)无身份 ID 概念:凭据全在 keychain
  // (channel_slack_bot_token / channel_slack_app_token),app_id 恒传
  // 空串由 Rust 忽略;配置门槛只剩 allowlist 非空。
  const isSlack = s.channelKind === "slack";
  const identity = (
    s.channelKind === "feishu" ? s.channelAppId : s.channelBotId
  ).trim();
  if ((!isSlack && !identity) || s.channelAllowlist.length === 0) return false;
  const llm = s.llm;
  const builtin = isBuiltinProvider(llm.provider);
  // Phase 3 Task 5:库 provider 路由(判定口径见
  // modelLibrary.ts::activeProfileProviderId —— 四个消费点共用,review I4)。
  // 带 provider_id 时省略 api_key / base_url。
  const providerId = activeProfileProviderId(s);
  await channelStart({
    kind: s.channelKind,
    app_id: isSlack ? "" : identity,
    allowlist: s.channelAllowlist,
    model: llm.model,
    reasoning_model: llm.reasoningModel || null,
    thinking_enabled: llm.thinking,
    // 内置 yunhou 不携带个人 key(空串占位,llm.ts::runAgent 同款先例,
    // Rust 侧走 JWT refresher);库 provider 路由时整键省略(凭据在 Rust)。
    api_key: providerId ? undefined : builtin ? "" : llm.apiKey,
    base_url: providerId ? undefined : llm.baseUrl,
    ...(providerId ? { provider_id: providerId } : {}),
    // i18n 在 React mount 前已同步初始化,i18next.language 是唯一真源;
    // detectSystemLocale 异步写回 store 前取到的 store.locale 只是兜底值,
    // 双源取值会引入歧义 —— 故以 i18next 优先,store 值仅作兜底。
    locale: i18next.language ?? s.locale ?? "zh-CN",
    coding_mode: s.codingMode,
    mirror_enabled: s.channelMirrorEnabled,
  });
  return true;
}

// ─── boot 自动拉起:等 entitlement 就绪 + 退避重试(B3,2026-08-26)────────
//
// 背景:boot 拉起与 entitlement 异步拉取(auth_tauri.rs
// spawn_initial_entitlement_fetch)竞态 —— snapshot=None 时 Rust 登录门
// `require_login` 返回 "entitlement: not logged in" 拒绝,旧路径只 toast
// 一次不重试,冷启动渠道静默没起来。

/** 等 auth store settled 的兜底超时:超时也继续尝试(宁可被门禁拒一次,
 *  也好过永久不拉起)。 */
const AUTH_SETTLE_TIMEOUT_MS = 10_000;

/** entitlement 类失败(门禁竞态)的退避节奏:2s / 5s / 10s,共 3 次。 */
const ENTITLEMENT_RETRY_DELAYS_MS = [2_000, 5_000, 10_000] as const;

/** 等 useAuth.settled 翻 true(已 settled 立即返回;超时/取消兜底返回)。 */
function waitAuthSettled(signal?: AbortSignal): Promise<void> {
  return new Promise<void>((resolve) => {
    if (signal?.aborted) {
      resolve();
      return;
    }
    const finish = () => {
      clearTimeout(timer);
      unsub();
      signal?.removeEventListener("abort", onAbort);
      resolve();
    };
    const timer = setTimeout(finish, AUTH_SETTLE_TIMEOUT_MS);
    const unsub = useAuth.subscribe((s) => {
      if (s.settled) finish();
    });
    const onAbort = () => finish();
    // 订阅完成后立刻再检一次,消除「检查→订阅」之间的竞态窗口。
    if (useAuth.getState().settled) {
      finish();
      return;
    }
    signal?.addEventListener("abort", onAbort, { once: true });
  });
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/**
 * boot 自动拉起入口(App.tsx):先等 auth settled,再调
 * [`startChannelFromStore`];仅当错误是 entitlement 门禁类
 * (消息以 `entitlement:` 开头,见 auth_tauri.rs 的两级门禁契约)
 * 才按 2s/5s/10s 退避重试 3 次 —— 其余错误(配置/网络/keychain)
 * 不重试。配置不齐(返回 false)保持现状静默跳过。最终失败继续抛出,
 * 由调用方(App.tsx)做 app_log + error toast。
 *
 * 传入 `signal` 可在循环期间取消(如用户关闭 channelEnabled 或
 * 组件 unmount),避免后台重试与用户操作竞态。
 */
export async function startChannelWhenReady(
  signal?: AbortSignal,
): Promise<boolean> {
  await waitAuthSettled(signal);
  for (let attempt = 0; ; attempt++) {
    if (signal?.aborted) return false;
    try {
      return await startChannelFromStore();
    } catch (e) {
      // Error 对象 throw 时 String(e) 会带 "Error: " 前缀,取 .message
      // 才能与 Rust 的 `entitlement:` 文案契约对齐。
      const msg = e instanceof Error ? e.message : String(e);
      // Rust `require_login` / `require_paid_access` 统一以 `entitlement:`
      // 前缀返回(参见 src-tauri/src/auth_tauri.rs 注释契约),比子串匹配
      // 稳定,不受文案微调/中英文影响。channel_start 自 2026-11-09 收敛为
      // 「登录门 + 仅内置路由的 builtin_chat 付费门」:BYOK / 模型库路由
      // (provider_id)登录即可全功能,内置 yunhou 路由仍要求有效订阅或试用
      // (见 channel_tauri.rs::require_channel_login_access)。
      const retryable = msg.startsWith("entitlement:");
      const delay = ENTITLEMENT_RETRY_DELAYS_MS[attempt];
      if (!retryable || delay === undefined) throw e;
      if (signal?.aborted) return false;
      await sleep(delay);
    }
  }
}

// ─── auth 恢复自愈(2026-08-29)────────────────────────────────────────────
//
// 背景(当日本机复盘):boot 自动拉起只在启动时跑一次 —— boot 恰逢未登录时
// `startChannelWhenReady` 的 entitlement 退避(2s/5s/10s)在 auth 恢复前几秒
// 就耗尽,之后没有任何代码路径会再触发 channel_start(auth:logged-in /
// entitlement-updated 都不接渠道),用户不手动进 Settings 点启动,渠道就整天
// 离线。这里补上自愈:订阅 useAuth 的「未登录(snapshot=null)→ 已登录
// (snapshot 非 null)」迁移(2026-11-09:BYOK 全功能,只看登录 —— 新快照
// 是 expired / cancelled 也一样拉起;续费等付费迁移不触发),迁移时若
// channelEnabled 且渠道未在运行,自动重走 startChannelWhenReady(复用其
// settled 等待 + entitlement 退避)。

/** 启动在途去重:boot 拉起与 auth 恢复自愈可能并发触发;Rust
 *  channel_start 重复调用会隐式 stop 旧实例,双发会互踢 WS 连接。首个
 *  调用在途时后续调用共享同一 Promise(首个调用方的 AbortSignal 生效,
 *  与单次调用的取消语义一致)。
 *  注意:Settings 手动启动走 `startChannelFromStore`(要即时反馈,
 *  不等 settled/退避),不在本去重范围内 —— 用户在退避在途时手动点
 *  「启动」理论上会双发一次(Rust 隐式 stop 旧实例后自愈),概率与后果
 *  都极低,接受。 */
let startWhenReadyInFlight: Promise<boolean> | null = null;

/** `startChannelWhenReady` 的在途去重变体 —— boot(App.tsx)与 auth 恢复
 *  自愈(watchChannelAuthRecovery)的统一入口。 */
export function startChannelWhenReadyOnce(
  signal?: AbortSignal,
): Promise<boolean> {
  if (!startWhenReadyInFlight) {
    startWhenReadyInFlight = startChannelWhenReady(signal).finally(() => {
      startWhenReadyInFlight = null;
    });
  }
  return startWhenReadyInFlight;
}

// ─── 渠道看门狗(2026-09-06)────────────────────────────────────────────
//
// 背景:boot 拉起(startChannelWhenReadyOnce)与 auth 恢复自愈
// (watchChannelAuthRecovery)都只在特定时机跑一次 —— 渠道后来死掉(WS
// 假死、panic)且 auth 无迁移时,没有任何路径再触发 channel_start,
// boot/自愈的失败也只落 app_log,渠道就一直离线到用户手动进 Settings。
// 看门狗周期性自检(60s,页面可见时):channelEnabled + auth 落定 +
// 已登录(不看付费,2026-11-09 BYOK 全功能)+ status.running === false
// + 无在途 start → 走
// startChannelWhenReadyOnce 自愈;连续失败指数退避(60s×2^n,上限
// 10 分钟),失败记 app_log(后台路径不弹 toast,参照 v2.1.7 刷屏事故
// 教训),恢复成功后重置退避。与 boot / auth 自愈共享
// startChannelWhenReadyOnce 在途去重,不造第二个并发源。
// 定时器启停与 analytics.ts 同款:登出/未登录立即停表,
// 组件卸载(App cleanup)整体拆除。
const WATCHDOG_TICK_MS = 60_000;
/** 连续失败退避上限:60s × 2^n 封顶 10 分钟。 */
const WATCHDOG_BACKOFF_MAX_MS = 10 * 60_000;

let watchdogInstalled = false;
let watchdogStopFn: (() => void) | null = null;
let watchdogTimer: ReturnType<typeof setInterval> | null = null;
let watchdogUnsubs: Array<() => void> = [];
/** 单拍在途标记:channelStatus + start 的 await 链期间重入 tick 直接跳过
 *  (退避计数只随真实尝试推进)。 */
let watchdogTickInFlight = false;
let watchdogFailCount = 0;
let watchdogNextRetryAt = 0;

function watchdogResetBackoff(): void {
  watchdogFailCount = 0;
  watchdogNextRetryAt = 0;
}

/** 自检前提:channelEnabled + auth 落定 + 已登录(snapshot 非 null);
 *  与 hostTurn.checkAuthGate 同口径 —— 当前选中**内置模型**且无付费权限
 *  时不启动(每 60s 的 start 必然被内置付费门拒绝,不如不空转;续费后
 *  auth store 更新经订阅联动重新评估);BYOK / expired / cancelled 登录
 *  即可,照常运行。页面可见性只在 tick 入口判(隐藏只压拍、不停表,
 *  避免可见性抖动带来 timer churn)。 */
function watchdogShouldRun(): boolean {
  const s = useStore.getState();
  const a = useAuth.getState();
  if (!(s.channelEnabled && a.settled && a.snapshot !== null)) return false;
  return (
    !isBuiltinProvider(s.llm.provider) ||
    snapshotHasPaidAccess(a.snapshot)
  );
}

async function watchdogTick(): Promise<void> {
  if (typeof document !== "undefined" && document.visibilityState !== "visible") {
    return; // 页面不可见不自检(睡眠/最小化场景,回 visible 时补一拍)
  }
  if (!watchdogShouldRun()) return;
  if (watchdogTickInFlight) return;
  if (Date.now() < watchdogNextRetryAt) return; // 退避窗口内
  // 与 boot 拉起 / auth 自愈共享在途去重:已有 start 在途时本拍跳过,
  // 不计入退避(startWhenReadyOnce 双发会互踢 WS 连接,见其上注释)。
  if (startWhenReadyInFlight) return;
  watchdogTickInFlight = true;
  try {
    try {
      const status = await channelStatus();
      // 已在运行(boot/手动启动拉起的):视为健康,顺带重置退避。
      if (status?.running) {
        watchdogResetBackoff();
        return;
      }
    } catch {
      // 状态查询失败不阻断自检:channel_start 幂等(重复 start 隐式 stop
      // 旧实例)—— 与 healChannelOnAuthRecovery 同一语义。
    }
    const ok = await startChannelWhenReadyOnce();
    if (ok) {
      if (watchdogFailCount > 0) {
        // 从连续失败中恢复:记一行 app_log 供排查,随后重置退避。
        try {
          const { appendAppLog } = await import("./tauri");
          void appendAppLog("channel", "info", {
            event: "watchdog_recovered",
            attempts: watchdogFailCount,
          }).catch(() => {});
        } catch {}
      }
      watchdogResetBackoff();
      return;
    }
    // 配置不齐(返回 false,未发起 invoke):不计失败、不退避、不记日志
    // —— 每拍重查很便宜,配置补齐后下一拍自然拉起。
  } catch (e) {
    watchdogFailCount += 1;
    watchdogNextRetryAt =
      Date.now() +
      Math.min(
        WATCHDOG_TICK_MS * 2 ** (watchdogFailCount - 1),
        WATCHDOG_BACKOFF_MAX_MS,
      );
    // 失败只落 app_log 不 toast:看门狗是后台路径(与
    // healChannelOnAuthRecovery 同款处理)。
    try {
      const { appendAppLog } = await import("./tauri");
      void appendAppLog("channel", "warn", {
        event: "watchdog_start_failed",
        error: String(e),
        attempts: watchdogFailCount,
      }).catch(() => {});
    } catch {}
  } finally {
    watchdogTickInFlight = false;
  }
}

function onWatchdogWake(): void {
  void watchdogTick();
}

function watchdogStartTimer(): void {
  if (watchdogTimer) return;
  watchdogTimer = setInterval(onWatchdogWake, WATCHDOG_TICK_MS);
  void watchdogTick(); // 启动即自检一拍;boot 在途时由共享去重挡掉
}

function watchdogStopTimer(): void {
  if (watchdogTimer) clearInterval(watchdogTimer);
  watchdogTimer = null;
}

/** 启停收敛点(与 analytics.ts 的登录态联动启停同款):两个 store 任一
 *  变化都过这里。登出/未落定/未启用 → 停表。 */
function watchdogUpdate(): void {
  if (watchdogShouldRun()) watchdogStartTimer();
  else watchdogStopTimer();
}

/**
 * 安装渠道看门狗(幂等,与 startChannelStatusPolling 同模式:重复调用
 * 返回同一个停止函数,StrictMode 双跑安全)。App boot 挂载,cleanup 停表
 * 并摘订阅。
 */
export function startChannelWatchdog(): () => void {
  if (watchdogInstalled && watchdogStopFn) return watchdogStopFn;
  watchdogInstalled = true;
  watchdogResetBackoff();
  watchdogUpdate();
  watchdogUnsubs = [
    useStore.subscribe(watchdogUpdate),
    useAuth.subscribe(watchdogUpdate),
  ];
  window.addEventListener("focus", onWatchdogWake);
  document.addEventListener("visibilitychange", onWatchdogWake);
  watchdogStopFn = () => {
    watchdogStopTimer();
    for (const u of watchdogUnsubs) u();
    watchdogUnsubs = [];
    window.removeEventListener("focus", onWatchdogWake);
    document.removeEventListener("visibilitychange", onWatchdogWake);
    watchdogResetBackoff();
    watchdogTickInFlight = false;
    watchdogInstalled = false;
    watchdogStopFn = null;
  };
  return watchdogStopFn;
}

/** 测试用:复位看门狗全部模块态(含退避计数与在途标记)。 */
export function __resetChannelWatchdogForTests(): void {
  watchdogStopFn?.();
  watchdogResetBackoff();
  watchdogTickInFlight = false;
}

/**
 * 订阅 auth 登录态迁移,登录恢复时自愈拉起 IM 渠道。返回 unsubscribe
 * (App.tsx 卸载时调,与 subscribeEntitlementRefresh 同模式)。
 *
 * 只关心「未登录 → 已登录」的迁移(snapshot null → 非 null,2026-11-09
 * BYOK 全功能):paid→paid / expired→active 的周期 entitlement 刷新或
 * 续费(无登出)不触发;未启用渠道(channelEnabled=false)或渠道已在
 * 运行时直接跳过。
 */
export function watchChannelAuthRecovery(): () => void {
  return useAuth.subscribe((s, prev) => {
    if (prev.snapshot !== null) return; // 之前已登录,非登录恢复
    if (s.snapshot === null) return; // 仍未登录
    void healChannelOnAuthRecovery();
  });
}

async function healChannelOnAuthRecovery(): Promise<void> {
  // channelEnabled 语义与 boot 自动拉起一致:勾选「启用」= 希望渠道尽量在线。
  // 2026-09-06 起手动停止成功会清掉该 flag(「停止=关闭,重启不再自动拉起」,
  // 见 SettingsChannel.onStop),所以这里读到的 true 一定是「用户希望在线」。
  if (!useStore.getState().channelEnabled) return;
  try {
    const status = await channelStatus();
    // 已在运行(如 boot 已拉起成功 / 用户已手动启动):不重启,避免打断
    // 健康连接上的在途 IM turn。
    // 已知边角(接受):status 查询与下方 start 之间存在 TOCTOU 窗口(窗口内
    // 别的路径刚拉起 → 本次 start 触发一次隐式 stop/重连);heal 不传
    // AbortSignal,用户在退避窗口内关掉 channelEnabled 不会取消本轮(最多
    // 多拉一次,下次迁移不再触发)。两者都是一次性自愈后果,不加机制。
    if (status?.running) return;
  } catch {
    // 状态查询失败不阻断自愈:channel_start 幂等(重复 start 隐式 stop 旧实例)。
  }
  try {
    await startChannelWhenReadyOnce();
  } catch (e) {
    // 失败只落 app_log 不 toast:auth 迁移是后台事件(可能发生在用户没看
    // 屏幕时),且下一次 auth 迁移会自然再试 —— 参照 v2.1.7 刷屏事故教训,
    // 后台路径不弹重复错误。
    try {
      const { appendAppLog } = await import("./tauri");
      void appendAppLog("channel", "warn", {
        event: "auth_recovery_start_failed",
        error: String(e),
      }).catch(() => {});
    } catch {}
  }
}

// ─── 登录丢失处置(2026-09-06 建立为付费丢失处置,2026-11-09 收敛为
// 登录丢失,与 watchChannelAuthRecovery 对偶)───────────────────────────
//
// 「已登录 → 登出」(snapshot 非 null → null)时:
// - 停运行中的 IM 渠道(fail closed —— Rust `channel_start` 的登录门只管
//   启动点,运行中的渠道不会自己停;Rust 侧另有 60s 登录看门狗
//   spawn_channel_login_watchdog 做硬兜底,这里是即时 UX 层:立即停 +
//   toast 告知)。
// - **不关 coding 模式、不看订阅状态**(BYOK 全功能:订阅 expired /
//   cancelled 但快照仍在 = 仍登录,渠道继续跑;coding 也不再因登出被关,
//   重新登录后一切照旧)。
// channelEnabled 刻意保留:用户「希望在线」的意图不变,重新登录后
// watchChannelAuthRecovery 会自动重连。

/**
 * 订阅 auth 登录态「已登录 → 登出」迁移,停 IM 渠道。
 * 返回 unsubscribe(App.tsx 卸载时调,与 watchChannelAuthRecovery 同模式)。
 */
export function watchChannelAuthLoss(): () => void {
  return useAuth.subscribe((s, prev) => {
    // 只认「已登录 → 登出」:prev 无快照(null → null 的写入)不触发;
    // 订阅过期 / 取消(非 null → 非 null)不算登录丢失,不处置。
    if (prev.snapshot === null) return;
    if (s.snapshot !== null) return;
    void handleChannelAuthLoss();
  });
}

async function handleChannelAuthLoss(): Promise<void> {
  let stopped = false;
  try {
    const status = await channelStatus();
    if (status?.running) {
      await channelStop();
      stopped = true;
    }
  } catch {
    // 状态查询/停止失败不阻断:Rust 登录看门狗 60s 内兜底停渠道。
  }
  if (stopped) {
    showToast("info", i18next.t("settings:channel.stoppedAuthLoss"));
  }
  if (stopped) {
    try {
      const { appendAppLog } = await import("./tauri");
      void appendAppLog("channel", "warn", {
        event: "auth_loss_teardown",
        channel_stopped: stopped,
      }).catch(() => {});
    } catch {}
  }
}

// ─── 启动失败文案(2026-09-06)────────────────────────────────────────────

/**
 * channel_start 失败的用户可见文案。entitlement 门禁类错误
 * ("entitlement: not logged in" / "subscription required (feature=…)"){
 * 是内部契约格式,不原样上屏 —— 此前 boot 自动拉起与顶栏镜像 icon 的
 * catch 直接把 `String(e)` 拼进 toast,用户会看到 plan=/status= 内部字段。
 */
export function channelStartErrorText(e: unknown): string {
  if (isEntitlementError(e)) {
    // 2026-11-09:复用 entitlementFriendlyText 分流 —— not logged in →
    // 登录提示;feature=builtin_chat → 内置模型订阅提示(IM 启动门禁对
    // 内置路由补了 builtin_chat 付费门,用户实际会看到这条)。不再一律
    // 映射成登录提示。
    const detail = e instanceof Error ? e.message : String(e);
    return entitlementFriendlyText(detail);
  }
  const msg = e instanceof Error ? e.message : String(e);
  return i18next.t("settings:channel.startFailed", {
    error: localizeChatError(msg, i18next.t),
  });
}
