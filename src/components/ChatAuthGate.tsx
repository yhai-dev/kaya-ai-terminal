// 桌面 Chat 使用资格门禁（仅 UI 软门；后端硬门见 Rust `check_chat_gates` / `require_paid_access`）。
// 仅保留「有效订阅」或「7 天试用期」两态可进桌面 Chat；未登录或试用到期/订阅过期时拦截，
// 保留纯终端使用，且不提供免费切 BYOK 绕过入口。
import { type ReactNode, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { useAuth, loginErrorKey, launchTrackedIntlOAuth, isNeverExpiresAt } from "../lib/auth";
import {
  authStartWechat,
  authStartGithub,
  authStartGoogle,
  authOpenPricing,
  authOpenConsole,
  REGION,
} from "../lib/tauri";
import { showToast } from "../lib/toast";
import { GoogleIcon, GitHubIcon } from "./icons";

/**
 * 资格失效付费等待轮询的退避间隔（秒）。每次 `checkEntitlement` 都会真实
 * 调 `/auth/refresh` 并 rotate refresh_token，30s 起步、翻倍、480s 封顶。
 */
const POLL_BACKOFF_SECS = [30, 60, 120, 240, 480];

/** setTimeout 的最大安全延迟(2^31-1 ms);更长的到期点分段重挂。 */
const MAX_TIMER_MS = 2_147_483_647;

/**
 * 桌面 Chat 锁定态:未登录,或无有效订阅 / 7 天试用。
 *
 * `hasPaidAccess()` 按 `Date.now()` 判定,时间流逝不会触发 zustand 更新 ——
 * 试用 / 订阅自然到期时门禁不会自己翻转。这里按最近到期时刻挂定时器、
 * 回到前台时复核;越过到期点即重算,并触发一次权威刷新
 * (`checkEntitlement`),让既有退避轮询接手。
 *
 * ChatAuthGate 与 Chat 面板共用本 hook,保证「输入栏锁定」与「整面板锁定」
 * 同一口径。
 */
function accessExpiryMs(snapshot: ReturnType<typeof useAuth.getState>["snapshot"]): number | null {
  if (!snapshot || snapshot.status !== "active") return null;
  const raw =
    snapshot.plan === "trial"
      ? snapshot.trial_expires_at
      : snapshot.subscription_expires_at;
  if (!raw || isNeverExpiresAt(raw)) return null;
  const parsed = new Date(raw).getTime();
  return Number.isFinite(parsed) ? parsed : null;
}

// 截止定时器与「付费 → 失权」权威刷新全应用只有一份所有权。
// 旧实现每个 useChatAccessLocked() 实例各挂一份(Chat 与 ChatAuthGate 各
// 调一次):同一次到期会打两次 checkEntitlement;到期后 delay 恒 50ms 又
// 依赖 tick 重挂,持续 50ms 空转。集中成 manager 后:一个 timer、一次
// paid→unpaid 刷新,到期后不再重挂截止定时器(失败重试交 ChatAuthGateNotice
// 既有有界退避)。
const accessListeners = new Set<() => void>();
let accessManagerStarted = false;
let accessTimer: ReturnType<typeof setTimeout> | null = null;
let accessWasPaid = false;
let accessUnsubscribe: (() => void) | null = null;

function clearAccessTimer(): void {
  if (accessTimer !== null) {
    clearTimeout(accessTimer);
    accessTimer = null;
  }
}

function armAccessTimer(): void {
  clearAccessTimer();
  const expiryMs = accessExpiryMs(useAuth.getState().snapshot);
  if (expiryMs === null) return;
  const delay = expiryMs - Date.now();
  if (delay <= 0) return;
  accessTimer = setTimeout(() => {
    accessTimer = null;
    syncChatAccessLock();
  }, Math.min(delay + 50, MAX_TIMER_MS));
}

function syncChatAccessLock(): void {
  const state = useAuth.getState();
  const paid = !!state.snapshot && state.hasPaidAccess();
  const wasPaid = accessWasPaid;
  // 先翻状态再广播:下面的 setState 会同步回调本函数,重入时不能再触发
  // 同一个下降沿。
  accessWasPaid = paid;
  // 付费 → 失权(自然到期 / 前台复核发现):整个应用只触发一次权威刷新。
  if (wasPaid && !paid && state.snapshot) {
    // 自然到期没有 auth store 快照更新;把单调的权益失效代际发布给
    // Composer 等发送意图所有者,续费恢复后旧等待任务不得复活。
    useAuth.setState((s) => ({ paidAccessLossEpoch: s.paidAccessLossEpoch + 1 }));
    void state.checkEntitlement().catch(() => {});
  }
  armAccessTimer();
  for (const listener of accessListeners) listener();
}

function onAccessVisibilityChange(): void {
  if (document.visibilityState === "visible") syncChatAccessLock();
}

function startAccessManager(): void {
  if (accessManagerStarted) return;
  accessManagerStarted = true;
  accessWasPaid = !!useAuth.getState().snapshot && useAuth.getState().hasPaidAccess();
  accessUnsubscribe = useAuth.subscribe(() => syncChatAccessLock());
  window.addEventListener("focus", syncChatAccessLock);
  document.addEventListener("visibilitychange", onAccessVisibilityChange);
  armAccessTimer();
}

function stopAccessManager(): void {
  if (!accessManagerStarted) return;
  accessManagerStarted = false;
  accessUnsubscribe?.();
  accessUnsubscribe = null;
  window.removeEventListener("focus", syncChatAccessLock);
  document.removeEventListener("visibilitychange", onAccessVisibilityChange);
  clearAccessTimer();
}

/** 所有访问 listener 共用的注册/注销:任何一条注销路径归零后都停 manager。 */
function subscribeAccessListener(listener: () => void): () => void {
  accessListeners.add(listener);
  startAccessManager();
  return () => {
    accessListeners.delete(listener);
    if (accessListeners.size === 0) stopAccessManager();
  };
}

export function useChatAccessLocked(): boolean {
  const snapshot = useAuth((s) => s.snapshot);
  const hasPaidAccess = useAuth((s) => s.hasPaidAccess);
  const [, setTick] = useState(0);
  useEffect(() => {
    const listener = () => setTick((n) => n + 1);
    return subscribeAccessListener(listener);
  }, []);
  return !(!!snapshot && hasPaidAccess());
}

export function ChatAuthGate({ children }: { children: ReactNode }) {
  const blocked = useChatAccessLocked();
  return (
    <>
      <div className="chat-auth-content" hidden={blocked} inert={blocked} aria-hidden={blocked}>
        {children}
      </div>
      <ChatAuthGateNotice />
    </>
  );
}

function ChatAuthGateNotice() {
  const { t } = useTranslation(["settings", "common"]);
  const snapshot = useAuth((s) => s.snapshot);
  const hasPaidAccess = useAuth((s) => s.hasPaidAccess);
  const settled = useAuth((s) => s.settled);
  const offlineRetrying = useAuth((s) => s.offlineRetrying);
  const [offlineRetryPending, setOfflineRetryPending] = useState(false);
  const [oauthPending, setOAuthPending] = useState(false);
  const oauthPendingRef = useRef(false);
  const startIntlOAuth = async (target: "google" | "github") => {
    if (oauthPendingRef.current) return;
    oauthPendingRef.current = true;
    setOAuthPending(true);
    try {
      await launchTrackedIntlOAuth(target, () =>
        target === "google" ? authStartGoogle() : authStartGithub()
      );
    } catch (e) {
      showToast("error", t(loginErrorKey(String(e))));
    } finally {
      oauthPendingRef.current = false;
      setOAuthPending(false);
    }
  };

  // 退避轮询使用 deps=[] 单次 effect：所有判定经 useAuth.getState() 现读，
  // 避免 snapshot 更新打断在途退避；续费成功后自动停止。
  useEffect(() => {
    let timer: ReturnType<typeof setTimeout> | null = null;
    let idx = 0;
    let cancelled = false;
    const scheduleNext = () => {
      if (cancelled) return;
      const s = useAuth.getState();
      if (!s.snapshot || !s.settled || s.hasPaidAccess()) return;
      const delay =
        POLL_BACKOFF_SECS[Math.min(idx, POLL_BACKOFF_SECS.length - 1)] * 1000;
      idx += 1;
      timer = setTimeout(() => {
        timer = null;
        if (cancelled) return;
        void useAuth.getState().checkEntitlement().catch(() => {});
        scheduleNext();
      }, delay);
    };
    const tryStart = () => {
      if (cancelled || timer) return;
      scheduleNext();
    };
    tryStart();
    const syncRetry = () => {
      const s = useAuth.getState();
      if (!s.snapshot || !s.settled || s.hasPaidAccess()) {
        if (timer) {
          clearTimeout(timer);
          timer = null;
        }
        idx = 0;
        return;
      }
      tryStart();
    };
    const unsub = useAuth.subscribe(syncRetry);
    // 自然到期时 manager 只调用 setTick 刷新 UI,失败时 auth store 没有
    // 任何 set(断言不触发 subscribe),deps=[] 的轮询 effect 就永远接不上。
    // 把同一个 syncRetry 接入 manager 的 accessListeners,让到期检查无论
    // 成功甚至失败都能在这里启动 30/60/120/240/480s 的有界退避。
    const unsubscribeAccess = subscribeAccessListener(syncRetry);
    return () => {
      cancelled = true;
      unsub();
      unsubscribeAccess();
      if (timer) clearTimeout(timer);
    };
  }, []);

  if (snapshot && hasPaidAccess()) return null;

  // 已登录但无有效订阅或试用已结束：引导续费/订阅，不给免费切自有模型入口。
  if (snapshot) {
    const notCovered =
      snapshot.status === "expired" &&
      !snapshot.has_access &&
      snapshot.subscription_expires_at !== null &&
      new Date(snapshot.subscription_expires_at).getTime() > Date.now();

    const needsRenew =
      (snapshot.status === "expired" && snapshot.plan !== "trial") ||
      (snapshot.status === "cancelled" && snapshot.plan !== "trial") ||
      ((snapshot.plan === "monthly" || snapshot.plan === "yearly") &&
        snapshot.subscription_expires_at !== null &&
        new Date(snapshot.subscription_expires_at).getTime() < Date.now());

    if (notCovered) {
      return (
        <div
          className="chat-auth-gate"
          data-testid="chat-auth-gate-not-covered"
        >
          <p className="chat-auth-gate-hint">
            {t("account.notCoveredWarning")}
          </p>
          <button
            className="ghost-btn"
            onClick={async () => {
              try {
                await authOpenConsole();
              } catch (e) {
                showToast("error", t(loginErrorKey(String(e))));
              }
            }}
            data-testid="chat-auth-gate-manage-web"
          >
            {t("account.manageOnWeb")}
          </button>
        </div>
      );
    }

    return (
      <div className="chat-auth-gate" data-testid="chat-auth-gate-renew">
        <p className="chat-auth-gate-hint">
          {t(
            needsRenew
              ? "account.gateExpiredHint"
              : "account.gateTrialEndedHint",
          )}
        </p>
        <button
          className="primary-btn"
          onClick={async () => {
            try {
              await authOpenPricing("monthly");
            } catch (e) {
              showToast("error", t(loginErrorKey(String(e))));
            }
          }}
          data-testid="chat-auth-gate-renew-btn"
        >
          {t(needsRenew ? "account.ctaRenew" : "account.ctaUpgrade")}
        </button>
      </div>
    );
  }

  // Round-4 review 修复(冷启动闪登录按钮):已登录用户冷启动时 snapshot
  // 初始 null,init() 的 auth_get_snapshot 通常在 boot refresh
  // (auth_tauri.rs spawn_initial_entitlement_fetch → refresh_once)应用
  // 新快照前 resolve 为 null —— 若此时直接渲染登录按钮,登录门会闪到
  // auth:entitlement-updated 到达才消失。settled=false 表示「还无法区分
  // boot refresh 在飞 vs 真未登录」→ 渲染占位,等 boot 链
  // 事件(entitlement-updated / logged-out / login-failed)落定:
  // - 已登录 → entitlement-updated 写入快照 → children
  // - 真未登录 → refresh_once NoEntry 分支 emit logged-out → 登录按钮
  // 边界(接受的取舍):已登录但 boot 时网络断开 → refresh 按退避表重试
  // 最长 ~31min,期间无事件,gate 保持占位 —— 登录本身也需网络,可接受。
  //
  // 2026-08-04 review:占位不再是纯空 div —— 渲染登录按钮(与 AccountChip
  // 占位对齐),冷启动 UI 不再缺登录入口(用户反馈:点拒绝 keychain 后
  // icon 长时间消失)。**可点击**(此前 disabled)—— 用户反馈第一次 keychain
  // Deny 后、第二次弹窗前(退避间隔内)按钮点了没反应,只能干等第二次落定
  // (方案 A 阈值)。可点即走登录流程(authStartWechat),无妨。
  if (!settled) {
    // 2026-08-31 W4 review 修复:boot/后台 refresh 退避全部耗尽(网络类
    // 错误)后,Rust 端 emit auth:refresh-offline → offlineRetrying=true。
    // 此前该场景与「boot refresh 还在飞」共用同一个无声占位,用户无任何
    // 离线信号,最长空等 1h。这里给出「网络异常,后台重试中」状态 +
    // 手动「重试」按钮(触发一次即时 auth_check_entitlement —— 与 focus
    // 补刷新同一命令,自己读 keychain,不依赖内存 snapshot);1h tick 与
    // focus 补刷新自愈路径不变。登录入口保留(ghost),占位不缺登录口
    // (2026-08-04 review 教训)。
    if (offlineRetrying) {
      return (
        <div className="chat-auth-gate" data-testid="chat-auth-gate-offline">
          <p className="chat-auth-gate-hint">{t("account.offlineRetrying")}</p>
          <button
            className="primary-btn"
            disabled={offlineRetryPending}
            onClick={async () => {
              // 防连点(R1):pending 期间再点是 no-op(disabled 已挡 UI
              // 层,这里兜程序化 click / 测试直接 fireEvent 的路径)。
              if (offlineRetryPending) return;
              setOfflineRetryPending(true);
              try {
                // 成功路径由 checkEntitlement 写 snapshot + 清
                // offlineRetrying;失败 toast(网络类错误归 network 文案)。
                await useAuth.getState().checkEntitlement();
              } catch (e) {
                showToast("error", t(loginErrorKey(String(e))));
              } finally {
                setOfflineRetryPending(false);
              }
            }}
            data-testid="chat-auth-gate-retry"
          >
            {t("account.ctaRetry")}
          </button>
          {REGION === "intl" ? (
            <div className="chat-auth-gate-actions">
              <button
                className="oauth-login-btn oauth-login-btn--compact"
                onClick={() => void startIntlOAuth("google")}
                disabled={oauthPending}
                data-testid="chat-auth-gate-offline-login-google"
              >
                <GoogleIcon size={14} />
                <span>{t("account.loginGoogle")}</span>
              </button>
              <button
                className="oauth-login-btn oauth-login-btn--compact"
                onClick={() => void startIntlOAuth("github")}
                disabled={oauthPending}
                data-testid="chat-auth-gate-offline-login-github"
              >
                <GitHubIcon size={14} />
                <span>{t("account.loginGithub")}</span>
              </button>
            </div>
          ) : (
            <button
              className="ghost-btn"
              onClick={async () => {
                try {
                  await authStartWechat();
                } catch (e) {
                  showToast("error", t(loginErrorKey(String(e))));
                }
              }}
              data-testid="chat-auth-gate-offline-login"
            >
              {t("account.loginWechat")}
            </button>
          )}
        </div>
      );
    }
    return (
      <div className="chat-auth-gate" data-testid="chat-auth-gate-pending">
        {REGION === "intl" ? (
          <div className="chat-auth-gate-actions">
            <button
              className="oauth-login-btn"
              onClick={() => void startIntlOAuth("google")}
              disabled={oauthPending}
              data-testid="chat-auth-gate-pending-google"
            >
              <GoogleIcon size={15} />
              <span>{t("account.loginGoogle")}</span>
            </button>
            <button
              className="oauth-login-btn"
              onClick={() => void startIntlOAuth("github")}
              disabled={oauthPending}
              data-testid="chat-auth-gate-pending-github"
            >
              <GitHubIcon size={15} />
              <span>{t("account.loginGithub")}</span>
            </button>
          </div>
        ) : (
          <button
            className="primary-btn"
            onClick={async () => {
              try {
                await authStartWechat();
              } catch (e) {
                showToast("error", t(loginErrorKey(String(e))));
              }
            }}
          >
            {t("account.loginWechat")}
          </button>
        )}
      </div>
    );
  }

  return (
    <div className="chat-auth-gate" data-testid="chat-auth-gate-locked">
      <p className="chat-auth-gate-hint">{t("account.loginHint")}</p>
      {REGION === "intl" ? (
        <div className="chat-auth-gate-actions">
          <button
            className="oauth-login-btn"
            onClick={() => void startIntlOAuth("google")}
            disabled={oauthPending}
            data-testid="chat-auth-gate-login-google"
          >
            <GoogleIcon size={15} />
            <span>{t("account.loginGoogle")}</span>
          </button>
          <button
            className="oauth-login-btn"
            onClick={() => void startIntlOAuth("github")}
            disabled={oauthPending}
            data-testid="chat-auth-gate-login-github"
          >
            <GitHubIcon size={15} />
            <span>{t("account.loginGithub")}</span>
          </button>
        </div>
      ) : (
        <button
          className="primary-btn"
          onClick={async () => {
            try {
              await authStartWechat();
            } catch (e) {
              showToast("error", t(loginErrorKey(String(e))));
            }
          }}
          data-testid="chat-auth-gate-login"
        >
          {t("account.loginWechat")}
        </button>
      )}
    </div>
  );
}
