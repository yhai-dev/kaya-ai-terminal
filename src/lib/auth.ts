// Round-137 (kaya OAuth 接入): 前端 auth store
//
// 登录流程:系统浏览器打开授权页 → bridge 页 → kaya:// OS scheme deep link
// 回 app;Rust 端 refresh_token 换 entitlement,前端只缓存 entitlement
// 视图(in-memory),不做任何 PII 持久化。登录失败走「对账式自愈」:
// auth:login-failed 事件触发 auth_get_snapshot 对账后端真相,不盲清本地态。
// 详见:
// docs/superpowers/specs/2026-07-30-kaya-yunhou-oauth-integration-design.md
//
// entitlement 验证完全靠 Rust 端 1h 后台刷新 + 启动立即 fetch,前端不做
// 实时验证(避免双层缓存逻辑混乱)。Rust 端两级门禁(`require_login` /
// `require_paid_access`)在 `llm_chat` / `llm_new_conversation` 入口挡住
// 未授权调用,前端只负责显示 + 提示(不参与安全判断)。

import { create } from "zustand";
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import i18n from "i18next";
// STAGING 唯一定义在 tauri.ts(review 修复:两份相同表达式有漂移风险)。
// tauri.ts 对本文件只有 type-only import,无运行时循环依赖。
import { STAGING } from "./tauri";

export type Plan = "trial" | "monthly" | "yearly";
export type Status = "active" | "expired" | "cancelled";
/** cn 微信 / intl GitHub 或 Google。对齐账号服务端 schema。 */
export type Provider = "wechat" | "github" | "google";

/** Rust `auth_refresh.rs::NEVER_EXPIRES_SENTINEL` 的镜像：历史 NULL 到期行的固定远未来哨兵。 */
export const NEVER_EXPIRES_SENTINEL = "9999-12-31T23:59:59Z";

/** 到期字段是否命中永久有效的内部哨兵（按 epoch 比较，不受本地时区影响）。 */
export function isNeverExpiresAt(value: string | null): boolean {
  return value !== null && new Date(value).getTime() === Date.parse(NEVER_EXPIRES_SENTINEL);
}

export interface EntitlementSnapshot {
  user_id: string;
  provider: Provider;
  nickname: string | null;
  email: string | null;
  plan: Plan;
  status: Status;
  /** 服务端 /auth/refresh 原样透传 —— false 且 expires_at 在未来 =
   *  订阅有效但未覆盖 kaya 桌面端(服务端 plan.apps 配置),区别于真过期。 */
  has_access: boolean;
  trial_started_at: string | null;
  trial_expires_at: string | null;
  subscription_expires_at: string | null;
  verified_at: string;
}

interface AuthStore {
  snapshot: EntitlementSnapshot | null;
  loading: boolean;
  /**
   * Round-4 review 修复:区分「boot refresh 还在飞」与「真未登录」。
   * 初始 false;以下任一到达才翻 true:
   * - init() 的 auth_get_snapshot resolve 到**非 null** snapshot
   *   (resolve null 不置 —— boot refresh 可能还在飞,见 init 注释;
   *   invoke 失败 catch 也不置,等 boot 链事件)
   * - auth:logged-in / auth:entitlement-updated / auth:logged-out /
   *   auth:login-failed 事件(真未登录时 Rust 端 refresh_once 的
   *   NoEntry 分支会 emit logged-out,见 auth_tauri.rs;round-5:该
   *   emit 无 replay、可能早于本文件 subscribeAuthEvents 注册而丢失,
   *   由 auth_get_snapshot 在 snapshot=None 且 boot 链终态时重发一次
   *   兜底,见 init 注释)
   * ChatAuthGate 据此决定渲染登录按钮还是无按钮占位(避免冷启动闪
   * 登录按钮)。loading 保留给 init 内部竞态守卫用,不承担此语义。
   */
  settled: boolean;
  /**
   * 2026-08-31 W4 review 修复:boot/后台 refresh 退避耗尽(网络类错误,
   * NETWORK_RETRY_BACKOFF_SECS 全败)后的「离线重试中」标志。Rust 端
   * refresh_with_backoff 耗尽时置 refresh_offline + emit
   * auth:refresh-offline;本标志只影响「snapshot=null 且 settled=false」
   * 的占位分支 —— ChatAuthGate 据此显示「网络异常,后台重试中」+ 手动
   * 重试按钮(auth_check_entitlement)。任一登录态事件(logged-in /
   * entitlement-updated / logged-out)或手动重试成功清掉。
   */
  offlineRetrying: boolean;
  /** 后台刷新的 epoch ms —— 仅用于显示「最后同步时间」，不参与判定。 */
  lastFetchedAt: number | null;
  /** 每观察到一次「有效权益 → 失权」下降沿递增（含无快照更新的自然到期）。 */
  paidAccessLossEpoch: number;
  /**
   * Round-130: 后端 entitlement 硬门拒绝时 llm.ts 触发该 flag 翻 true。
   * App.tsx 订阅该 flag，true 时自动打开 Settings（然后立即 reset）。
   * 走 zustand 而不是 Tauri event listen —— 避免 App.tsx 多一个
   * `await import("@tauri-apps/api/event")` 调 listen()，跟 vitest
   * `vi.mock` 配合 dynamic import 的并发 bug 冲突。
   */
  requestSettingsOpen: boolean;
  /**
   * 2026-09-06:requestSettingsOpen 消费时落地 tab 的可选指定。默认 null =
    * 不改变落地 tab(保留既有行为:发起方不指定时落在 settingsInitialTab
    * 当前值);仅「切自有模型」引导等场景显式给 "models"(模型配置页)。
    * App.tsx 消费后复位回 null,防粘住。
    */
  requestSettingsTab: "account" | "general" | "models" | null;

  init: () => Promise<void>;
  startWechat: () => Promise<void>;
  startGithub: () => Promise<void>;
  startGoogle: () => Promise<void>;
  logout: () => Promise<void>;
  checkEntitlement: () => Promise<void>;
  openPricing: (plan?: "monthly" | "yearly") => Promise<void>;
  /** 读缓存的 snapshot，不重新拉网络。 */
  getSnapshotCached: () => EntitlementSnapshot | null;
  /** 综合判断:付费级功能是否可用(两级门禁的高一级,原 isChatAllowed)。
   *  Round-130 review 后只是 UI 显示用,真验证在 Rust 端。 */
  hasPaidAccess: () => boolean;
  /** Round-130: llm.ts 后端硬门拒绝时调，App.tsx 订阅后打开 Settings。 */
  setRequestSettingsOpen: (open: boolean) => void;
  /** 2026-09-06:指定打开 Settings 时落的 tab(见 requestSettingsTab)。 */
  setRequestSettingsTab: (tab: "account" | "general" | "models" | null) => void;
  /** 最近一次在前端点击发起的 Intl OAuth 登录方式（供手动粘贴令牌兜底预选）。 */
  lastOAuthProvider: "google" | "github" | null;
  setLastOAuthProvider: (provider: "google" | "github" | null) => void;
}

// checkEntitlement 每次都会真的 rotate refresh_token。App 全局的
// subscribeEntitlementRefresh 与 ChatAuthGate 的到期 manager 会在同一个
// focus / visibility 事件里各触发一次;同一时刻的并发调用必须单飞,否则
// Rust op_lock 串行后仍会真的轮换两次。没有等待者共享同一在途 Promise,
// 完成(成功或失败)后清空,不缓存结果也不阻止下一轮真实刷新。
let checkEntitlementInFlight: Promise<void> | null = null;

export const useAuth = create<AuthStore>((set, get) => ({
  snapshot: null,
  loading: false,
  settled: false,
  offlineRetrying: false,
  lastFetchedAt: null,
  paidAccessLossEpoch: 0,
  requestSettingsOpen: false,
  requestSettingsTab: null,
  lastOAuthProvider: null,

  init: async () => {
    set({ loading: true });
    // 竞态守卫基准(review low):catch 分支要用它判断 await 期间是否有
    // 更新的登录态写入(auth:logged-in 的 lastFetchedAt = Date.now(),
    // 晚于本次发起),有则只翻 loading,不清新登录态。
    const startedAt = get().lastFetchedAt ?? 0;
    try {
      // 先读缓存（启动时从 Tauri State 拿，不重新 verify）
      const cached = await invoke<EntitlementSnapshot | null>("auth_get_snapshot");
      if (cached) {
        const fetchedAt = new Date(cached.verified_at).getTime();
        // 竞态守卫(review low):await 期间 auth:logged-in /
        // entitlement-updated 事件可能已写入更新的 snapshot(事件的
        // lastFetchedAt = Date.now(),晚于本次 fetch 的 verified_at),
        // 此时跳过旧 snapshot 写入,避免覆盖新登录态。
        // 残余 race(review round-3,接受,与下方 login-failed 对账注释同
        // 取舍):本守卫只防 logged-in 方向,不防 logged-out —— await 期间
        // auth:logged-out 已把 snapshot 清成 null 时,!prev.snapshot 分支
        // 通过,过期 cached snapshot 会被写回。UI-only 且几乎不可达(启动
        // init 与用户登出需同毫秒),下轮 1h 后台刷新 / entitlement-updated
        // 自愈。
        const prev = get();
        if (!prev.snapshot || (prev.lastFetchedAt ?? 0) <= fetchedAt) {
          // resolve 到非 null snapshot = 登录态已定,settled 翻 true
          // (round-4:ChatAuthGate 收起占位)。else 分支是 await 期间已有
          // 更新事件写入 —— 事件 handler 自己已置 settled,这里不动。
          set({
            snapshot: cached,
            loading: false,
            lastFetchedAt: fetchedAt,
            settled: true,
            // 有 snapshot = 在线,清掉离线重试标志(W4)
            offlineRetrying: false,
          });
        } else {
          set({ loading: false });
        }
      } else {
        // cached=null 时不写 snapshot —— 事件可能已在 await 期间写入
        // 登录态,保持现状只翻 loading。
        // round-4:同样**不置 settled** —— resolve null 可能是 boot
        // refresh 还在飞(已登录用户冷启动 snapshot 初始 None),真未
        // 登录会由 refresh_once NoEntry 分支 emit logged-out 来落定。
        // round-5:该 emit 无 replay、几乎必然早于 subscribeAuthEvents
        // 注册而丢失;真未登录的落定实际依赖后端的 pull 式重发 ——
        // auth_get_snapshot(就是上面这个 invoke)在 snapshot=None 且
        // boot_refresh_done 已置位时重发一次 auth:logged-out(见
        // auth_tauri.rs),App.tsx 保证 subscribe 先于 init,重发必然
        // 被听到,logged-out handler 会把 settled 翻 true。
        set({ loading: false });
      }
    } catch {
      // 与 resolve 路径同一竞态守卫:await 期间 logged-in 已写入新登录态
      // (lastFetchedAt 晚于本次发起)时,invoke reject 不能把它误清。
      // round-4:catch 不置 settled —— IPC 失败不代表未登录,等 boot 链
      // 事件(entitlement-updated / logged-out / login-failed)落定。
      const prev = get();
      if (!prev.snapshot || (prev.lastFetchedAt ?? 0) <= startedAt) {
        set({ snapshot: null, loading: false, lastFetchedAt: null });
      } else {
        set({ loading: false });
      }
    }
  },

  startWechat: async () => {
    await invoke("auth_start_wechat", {
      args: { staging: STAGING },
    });
  },

  startGithub: async () => {
    await launchTrackedIntlOAuth("github", () =>
      invoke("auth_start_github", {
        args: { staging: STAGING },
      })
    );
  },

  startGoogle: async () => {
    await launchTrackedIntlOAuth("google", () =>
      invoke("auth_start_google", {
        args: { staging: STAGING },
      })
    );
  },

  logout: async () => {
    await invoke("auth_logout");
    // 2026-08-31 R1:本地同步清 offlineRetrying —— logout = 会话终结,
    // 离线重试语义随之失效(与 Rust 侧 auth_logout 清 refresh_offline
    // 对齐;auth:logged-out 事件 handler 也会清,这里是双保险)。
    set({
      snapshot: null,
      lastFetchedAt: null,
      offlineRetrying: false,
      lastOAuthProvider: null,
    });
  },

  checkEntitlement: () => {
    if (checkEntitlementInFlight) return checkEntitlementInFlight;
    const request = (async () => {
      const snap = await invoke<EntitlementSnapshot>("auth_check_entitlement");
      // 手动/补刷成功 = 网络已恢复,清掉离线重试标志(W4)
      set({ snapshot: snap, lastFetchedAt: Date.now(), offlineRetrying: false });
    })();
    checkEntitlementInFlight = request;
    const clear = () => {
      if (checkEntitlementInFlight === request) checkEntitlementInFlight = null;
    };
    void request.then(clear, clear);
    return request;
  },

  openPricing: async (plan) => {
    await invoke("auth_open_pricing", {
      args: { plan, staging: STAGING },
    });
  },

  getSnapshotCached: () => get().snapshot,

  // 2026-08-25 两级门禁改名(原 isChatAllowed):chat 已放宽为登录即可,
  // 本判定现在的语义是「付费级功能(内置模型/coding/IM 渠道)可用」。
  // 判定本体在纯函数 snapshotHasPaidAccess(store 外,供 auth 迁移检测等
  // 需要对 prev snapshot 判定的调用方复用),这里只做 get() 委托。
  hasPaidAccess: () => snapshotHasPaidAccess(get().snapshot),

  setRequestSettingsOpen: (open) => set({ requestSettingsOpen: open }),

  setRequestSettingsTab: (tab) => set({ requestSettingsTab: tab }),

  setLastOAuthProvider: (provider) => set({ lastOAuthProvider: provider }),
}));

/** 同账号刷新订阅资料不影响待办操作。退出再登录即使是同一账号也已跨越登录边界。 */
export function subscribeLoginChange(onChange: (wasSignedIn: boolean) => void): () => void {
  return useAuth.subscribe(({ snapshot: next }, { snapshot: prev }) => {
    if (next?.user_id !== prev?.user_id || next?.provider !== prev?.provider) onChange(!!prev);
  });
}

let oauthLaunchGeneration = 0;

/**
 * 统一追踪 Intl OAuth 发起方式并在打开系统浏览器失败时回滚 `lastOAuthProvider`,
 * 供 SettingsAccount、ChatAuthGate 与 `useAuth` store 复用。
 */
export async function launchTrackedIntlOAuth(
  target: "google" | "github",
  launcher: () => Promise<void>
): Promise<void> {
  const myGen = ++oauthLaunchGeneration;
  const prev = useAuth.getState().lastOAuthProvider;
  useAuth.getState().setLastOAuthProvider(target);
  try {
    await launcher();
  } catch (e) {
    if (
      oauthLaunchGeneration === myGen &&
      useAuth.getState().lastOAuthProvider === target
    ) {
      useAuth.getState().setLastOAuthProvider(prev);
    }
    throw e;
  }
}

/**
 * 纯判定:该 snapshot 是否具备付费级访问(两级门禁的高一级)。
 * 与 Rust `EntitlementSnapshot::has_paid_access` 逐行镜像。
 * 从 store 方法里抽出来(2026-08-29,渠道 auth 恢复自愈):store 方法只能读
 * 当前态,useAuth.subscribe 的迁移检测需要对 **prev** snapshot 判定,故共享
 * 本纯函数,判定逻辑不双写。
 */
export function snapshotHasPaidAccess(
  snap: EntitlementSnapshot | null,
): boolean {
  if (!snap) return false;
  if (snap.status !== "active") return false;
  const now = Date.now();
  if (snap.plan === "trial" && snap.trial_expires_at) {
    return new Date(snap.trial_expires_at).getTime() > now;
  }
  if (
    (snap.plan === "monthly" || snap.plan === "yearly") &&
    snap.subscription_expires_at
  ) {
    return new Date(snap.subscription_expires_at).getTime() > now;
  }
  return false;
}

/**
 * Rust 两级门禁错误契约(auth_tauri.rs `require_login` / `require_paid_access`):
 * Err 文本统一以 "entitlement:" 开头,后续内容("not logged in" /
 * "subscription required (feature=…, plan=…, status=…)")是内部诊断格式。
 * 凡把 invoke 错误上屏(toast / 消息卡)的地方先过本判定,命中改走 i18n
 * 文案,内部格式不直接展示给用户。
 */
export function isEntitlementError(e: unknown): boolean {
  const msg = e instanceof Error ? e.message : String(e);
  return msg.startsWith("entitlement:");
}

export { entitlementFriendlyText } from "./entitlementText";

/**
 * Round-137 review 修复:后端 login-failed / invoke error 的 payload 收敛到
 * i18n key(zh-first UI,reqwest 英文详情 + 攻击者可控文本不进 toast)。
 * 后端侧已做两道收敛:oauth error code 走白名单(whitelist_oauth_error_code),
 * description 只进 dev log;这里再把剩余的静态串 / reqwest 错误归类。
 * 返回值是 settings namespace 下的 key(组件内 t() 已带 ns 前缀直接用;
 * 非组件处用 i18n.t 需自行补 "settings:")。
 */
export function loginErrorKey(payload: string): string {
  // 白名单 oauth error code(Rust whitelist_oauth_error_code 原样透出)
  switch (payload) {
    case "access_denied":
    case "app_not_found":
    case "app_disabled":
    case "user_not_found":
    case "user_suspended":
    case "wechat_upstream":
    case "wechat_no_unionid":
    case "google_upstream":
    case "auth_failed":
      return `account.loginError.${payload}`;
  }
  if (payload.includes("missing token")) {
    return "account.loginError.missing_token";
  }
  if (payload.includes("unauthorized") || payload.includes("session expired")) {
    return "account.loginError.unauthorized";
  }
  // 本地 opener / keychain 类错误(authStartWechat / authOpenPricing /
  // authLogout 的 invoke 失败,不是后端 auth 错误)
  if (payload.startsWith("open_url:")) {
    return "account.loginError.open_url";
  }
  // 2026-08-04:logout 部分失败(auth_logout clear_tokens 被拒)→ 专用文案,
  // 必须在通用 keychain → local 之前(分支顺序锁)。
  if (payload.startsWith("keychain delete failed during logout")) {
    return "account.loginError.logoutPartial";
  }
  if (payload.includes("keychain")) {
    return "account.loginError.local";
  }
  // ⚠️ 脆弱点(2026-08-31 W4 评审记录,有意保留机制):"timed out" /
  // "connect" / "dns" 是对 reqwest 英文错误文案的 grep —— reqwest 升级
  // 改文案时这些分支会静默失效落回 auth_failed。vitest 用例
  // (auth.test.ts 的 loginErrorKey describe)锁定当前文案映射;reqwest
  // 升级后若 network 归类回归,先核对测试 fixture 是否还是真实错误串。
  if (
    payload.startsWith("refresh failed:") ||
    payload.startsWith("refresh envelope") ||
    payload.includes("error sending request") ||
    // reqwest JSON 解码失败(RefreshError::Network("error decoding response
    // body: …"),auth_tauri.rs 的 resp.json())也是 network 语义(review round-3)
    payload.includes("error decoding") ||
    payload.includes("timed out") ||
    payload.includes("connect") ||
    payload.includes("dns")
  ) {
    return "account.loginError.network";
  }
  return "account.loginError.auth_failed";
}

/**
 * 强制刷新 entitlement(静默版)。调用方自己控制节奏(focus 去重 / 轮询
 * 退避),这里只负责:失败静默(加速路径,靠 1h 后台 tick / 下次触发自愈)。
 * 不会像 Settings 的手动按钮那样 toast 错误 —— 轮询期间用户大概率在
 * 别处(付费),不能弹错。
 *
 * 2026-08-29(v2.1.7 事故修复):删掉「无 snapshot 直接 return」的早退 ——
 * snapshot=None ≠ keychain 无 token(boot refresh 网络失败 / 退避耗尽后
 * snapshot 最长 1h 为 None,而 keychain 里 refresh_token 仍在)。
 * `auth_check_entitlement`(auth_tauri.rs)自己读 keychain,不依赖内存
 * snapshot;真未登录时 keychain NoEntry 静默失败,无害。由此 focus 补刷
 * (60s 去重)成为 boot 失败后的自愈路径,不再等 1h 后台 tick。
 */
async function refreshEntitlementSilently(): Promise<void> {
  try {
    await useAuth.getState().checkEntitlement();
  } catch {
    // 静默:focus 补刷 / 轮询是加速路径,失败靠 1h 后台 refresh 兜底。
  }
}

/** focus 补刷去重窗口(ms)。`auth_check_entitlement` 每次都会 rotate
 *  refresh_token(keychain 写 + 服务端 rotate),用户频繁 Cmd+Tab 切窗口
 *  不能放大成 rotate 风暴 —— 60s 内只补刷一次,与 SettingsAccount 此前
 *  的局部 FOCUS_STALE_MS 语义一致。 */
const FOCUS_REFRESH_MIN_INTERVAL_MS = 60_000;

/** 窗口聚焦 / 从后台回前台补刷 entitlement(App.tsx 启动时调一次,
 * 与 subscribeAuthEvents 并列)。这是 auth_tauri.rs 注释里承诺但此前未
 * 实现的「窗口 focus 补刷」—— 支付完成同步三路(deep-link 回跳即时 /
 * focus 补刷 / 1h 后台 refresh)中的第二路:
 *
 * - deep-link `kaya://billing/callback` 只在网站**主动唤起** scheme 时
 *   触发(handle_billing_callback);用户手动切回 / 网站没配 scheme 唤起
 *   时,切回 app 的 focus 事件是唯一即时信号。
 * - 此前 SettingsAccount 有个**局部** focus 补刷(仅 Settings 页挂载期间
 *   生效)—— 用户不开 Settings 时(左下角 ChatAuthGate 场景)永远不触发,
 *   付费后 gate 一直显示「立即续费」直到 1h 后台 tick。
 * - 60s 去重(去重状态挂在订阅闭包内,每个订阅实例独立)+ 静默失败,
 *   见 FOCUS_REFRESH_MIN_INTERVAL_MS / refreshEntitlementSilently 注释。
 *   (2026-08-29 起不再「无 snapshot 跳过」:snapshot None 也可能是 boot
 *   刷新失败,补刷本身就是自愈路径。)
 *
 * 返回 cleanup(App.tsx 卸载时调用,与 subscribeAuthEvents 的 unlisten 一致)。
 */
export function subscribeEntitlementRefresh(): () => void {
  // 闭包内去重状态:一个 App 实例只有一个订阅,等价于模块级;独立闭包
  // 让测试(HMR 重订阅)拿到干净状态,无需模块级重置钩子。
  let lastFocusRefreshAt = 0;
  const onForeground = () => {
    const now = Date.now();
    if (now - lastFocusRefreshAt < FOCUS_REFRESH_MIN_INTERVAL_MS) return;
    lastFocusRefreshAt = now;
    void refreshEntitlementSilently();
  };
  const onFocus = () => onForeground();
  const onVisibility = () => {
    // macOS 窗口失焦再聚焦时 WebView window focus 事件可能不 fire
    // (WKWebView 特性),visibilitychange 回 visible 是等价信号,双保险。
    // Windows 移植 Phase 3b:Chromium(WebView2)两个事件都可靠 fire,
    // 双监听只是幂等双保险(60s 去重兜底),无害,保留不分叉。
    if (document.visibilityState === "visible") onForeground();
  };
  window.addEventListener("focus", onFocus);
  document.addEventListener("visibilitychange", onVisibility);
  return () => {
    window.removeEventListener("focus", onFocus);
    document.removeEventListener("visibilitychange", onVisibility);
  };
}

// 全局事件订阅（App.tsx 启动时调一次）
export async function subscribeAuthEvents(): Promise<UnlistenFn[]> {
  return Promise.all([
    listen<EntitlementSnapshot>("auth:logged-in", (e) => {
      useAuth.setState({
        snapshot: e.payload,
        lastFetchedAt: Date.now(),
        settled: true,
        // 登录成功 = 在线,清掉离线重试标志(W4)
        offlineRetrying: false,
        lastOAuthProvider: null,
      });
    }),
    listen("auth:logged-out", () => {
      // round-4:settled 翻 true —— 真未登录(boot NoEntry)也走这里,
      // ChatAuthGate 从占位切到登录按钮。
      useAuth.setState({
        snapshot: null,
        lastFetchedAt: null,
        settled: true,
        offlineRetrying: false,
        lastOAuthProvider: null,
      });
    }),
    listen<EntitlementSnapshot>("auth:entitlement-updated", (e) => {
      useAuth.setState({
        snapshot: e.payload,
        lastFetchedAt: Date.now(),
        settled: true,
        offlineRetrying: false,
      });
    }),
    // 2026-08-31 W4:deep-link 登录的网络类失败进入退避重试
    // (auth_tauri.rs handle_deep_link_url)—— 每次重试前 emit 一次,
    // toast 提示「登录重试中」(showToast 同文案去重,重复 emit 只重置
    // 消失计时,不刷屏)。
    listen("auth:login-retrying", () => {
      void import("./toast").then(({ showToast }) => {
        showToast("info", i18n.t("settings:account.loginRetrying"));
      });
    }),
    // 2026-08-31 W4:boot/后台 refresh 退避耗尽(网络类全败)→ 置离线
    // 重试标志,ChatAuthGate 占位分支显示「网络异常」+ 手动重试按钮。
    // settled 保持 false:仍无法区分断网与真未登录(与 boot 退避期间的
    // 取舍一致),只是从无声占位变成有信号占位。
    listen("auth:refresh-offline", () => {
      useAuth.setState({ offlineRetrying: true });
    }),
    listen<string>("auth:login-failed", (e) => {
      // round-4:事件到达即 settled(登录尝试已有定论),对账结果只更新
      // snapshot,不再动 settled。
      // review R2 W4:登录有定论 → 「离线重试中」语义同时失效,清
      // offlineRetrying(否则 boot 耗尽 → 重新扫码失败的组合下残留
      // true,reload 后误显「后台重试中」占位)。Rust 侧 refresh_offline
      // 在 deep-link 终态失败处同样已清。
      useAuth.setState({ settled: true, offlineRetrying: false });
      // Round-137:不直接清 snapshot —— Rust 端 4 个 login-failed emit 点
      // (deep-link error/invalid/refresh-failed + paste-401)都不清后端
      // snapshot;唯一清后端 snapshot 的路径是 apply_refresh_unauthorized,
      // 它 emit 的是 auth:logged-out 不是 login-failed。所以这里改为调
      // auth_get_snapshot 对账后端真相:垃圾 deep link 不会把用户"视觉
      // 登出";paste-401 后端保留旧会话时,对账也正确把 UI 恢复成旧账号。
      // 残余 race(亚毫秒级,UI-only,接受):invoke 读的是 invoke 时刻的
      // 后端态,若 logged-in/logged-out 事件在 invoke resolve 前先到,
      // 对账结果会覆盖更新态 —— 下轮 entitlement-updated 自愈。
      invoke<EntitlementSnapshot | null>("auth_get_snapshot")
        .then((snap) => {
          useAuth.setState({ snapshot: snap, lastFetchedAt: snap ? Date.now() : null });
        })
        .catch(() => {
          // invoke 失败兜底:保持现状不动,下个 1h 周期自愈
        });
      // 动态 import toast 避免循环依赖
      void import("./toast").then(({ showToast }) => {
        // payload 收敛到 i18n key(review 修复:后端白名单 code /
        // 静态串 / reqwest 英文详情都不直接进 toast)
        showToast("error", i18n.t(`settings:${loginErrorKey(e.payload)}`));
      });
    }),
    listen("auth:login-external", () => {
      // spec §8 CSRF 缓解:deep link 不是本次 auth_start_wechat 发起的
      // (外部跳转)。refresh 验证照走,但 toast 提醒用户确认账号。
      void import("./toast").then(({ showToast }) => {
        showToast("warning", i18n.t("settings:account.loginExternal"));
      });
    }),
    // 2026-08-04:登录(deep-link / paste-token)成功但 refresh_token 没落盘
    // (keychain 写被拒 / 锁定)→ 本进程可用、重启后必然登出,必须提前
    // 提示(auth_tauri.rs 仅在登录路径 emit;自动 refresh 路径靠
    // unpersisted_rt 自愈,不打扰用户)。
    listen("auth:login-warning", () => {
      void import("./toast").then(({ showToast }) => {
        showToast("warning", i18n.t("settings:account.loginWarningKeychain"));
      });
    }),
    listen("billing:paid", () => {
      // 网页端支付完成的 deep-link 回跳(kaya://billing/callback):
      // Rust 端已刷新 entitlement 并 emit auth:entitlement-updated 更新
      // snapshot,这里只补一条提示(ToastKind 无 success,用 info)。
      void import("./toast").then(({ showToast }) => {
        showToast("info", i18n.t("settings:account.billingPaid"));
      });
    }),
  ]);
}
