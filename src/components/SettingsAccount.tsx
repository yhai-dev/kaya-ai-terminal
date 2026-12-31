// Round-137: Settings → 账户 tab
//
// 展示 yunhouai.com entitlement 的视图缓存。登录走系统浏览器 + bridge 页 +
// OS scheme(kaya://auth/wechat-callback);升级/续费也在系统浏览器打开。
// kaya 本地不持久化 PII。
// 详见 docs/superpowers/specs/2026-07-30-kaya-yunhou-oauth-integration-design.md

import { useTranslation } from "react-i18next";
import { useState, useCallback, useEffect, useRef } from "react";
import { useAuth, loginErrorKey, launchTrackedIntlOAuth, isNeverExpiresAt } from "../lib/auth";
import {
  authStartWechat,
  authStartGithub,
  authStartGoogle,
  authOpenPricing,
  authOpenConsole,
  authLogout,
  authCompleteCallback,
  STAGING,
  REGION,
} from "../lib/tauri";
import { showToast } from "../lib/toast";
import { askConfirm } from "../lib/confirmDialog";
import { PersonIcon, GoogleIcon, GitHubIcon } from "./icons";
import { useScopedDraft } from "./AppNavigation";

/** 挂载自动刷新阈值:snapshot 超过 5min 未同步则拉一次。 */
const MOUNT_STALE_MS = 5 * 60 * 1000;

/** 到期日统一 YYYY-MM-DD(本地时区、补零):不随 OS 语言/系统 locale 变。 */
function formatLocalDate(ms: number): string {
  const d = new Date(ms);
  const mm = String(d.getMonth() + 1).padStart(2, "0");
  const dd = String(d.getDate()).padStart(2, "0");
  return `${d.getFullYear()}-${mm}-${dd}`;
}

export function SettingsAccount() {
  const { t } = useTranslation("settings");
  const snapshot = useAuth((s) => s.snapshot);
  const checkEntitlement = useAuth((s) => s.checkEntitlement);
  const lastOAuthProvider = useAuth((s) => s.lastOAuthProvider);
  const [refreshing, setRefreshing] = useState(false);
  // review 修复:copy 提示的 1.5s 定时器 —— ref 持有 + unmount 清理,
  // 避免对已卸载组件 setState(切换 Settings tab 强制重建组件时)。
  const copyTimerRef = useRef<number | null>(null);
  const [busyAction, setBusyAction] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  // 高级折叠:手动粘贴登录令牌(round-137 兜底:扫码后 kaya 没自动打开时,
  // 从浏览器登录完成页的「复制登录令牌」按钮拿 token 粘进来)
  const [advancedOpen, setAdvancedOpen] = useState(false);
  const [accessTokenInput, setAccessTokenInput] = useState("");
  const [refreshTokenInput, setRefreshTokenInput] = useState("");
  const [manualProvider, setManualProvider] = useState<"auto" | "google" | "github">(
    () => lastOAuthProvider ?? "auto"
  );
  // 安全审查 Task 4:refresh_token 输入默认遮蔽(type=password),
  // show/hide toggle 模式与 Settings.tsx 的 apiKey 输入一致。
  const [showRefreshToken, setShowRefreshToken] = useState(false);
  const [submittingToken, setSubmittingToken] = useState(false);
  const tokenPending = useRef(false);
  const loginPendingRef = useRef(false);

  useEffect(() => {
    setManualProvider(lastOAuthProvider ?? "auto");
  }, [lastOAuthProvider]);
  useScopedDraft({
    id: "account:manual-login",
    label: t("account.advanced.manualTokenTitle"),
    isDirty: () => !!(accessTokenInput || refreshTokenInput),
    isSaving: () => tokenPending.current,
    discard: () => { setAccessTokenInput(""); setRefreshTokenInput(""); },
  });

  // 新鲜度:tab 挂载时 snapshot 超过 5min 没同步 → 自动刷新一次
  // (refresh 即 rotate 是既定路径;节流防撞账号服务端限流)。
  // 只在挂载时评估一次,不跟随 lastFetchedAt 重复触发。
  useEffect(() => {
    if (!useAuth.getState().snapshot) return;
    const staleMs = Date.now() - (useAuth.getState().lastFetchedAt ?? 0);
    if (staleMs > MOUNT_STALE_MS) {
      void useAuth
        .getState()
        .checkEntitlement()
        .catch(() => {
          // 失败静默:toast 已由 Rust 端事件/loginErrorKey 路径覆盖,
          // 缓存 snapshot 继续展示,下个 1h 周期自愈。
        });
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // ⚠️ 2026-08-08:本组件的局部 window focus 补刷已移除 —— 统一到 auth.ts 的
  // subscribeEntitlementRefresh(App.tsx 启动时全局注册,不依赖 Settings
  // 页是否打开)。此前仅 Settings 挂载期间生效,左下角 ChatAuthGate 场景
  // (用户不开 Settings 直接付费)永远覆盖不到。

  const onLogin = useCallback(
    async (provider: "wechat" | "github" | "google") => {
      if (loginPendingRef.current) return;
      loginPendingRef.current = true;
      try {
        setBusyAction("login");
        if (provider === "google" || provider === "github") {
          await launchTrackedIntlOAuth(provider, () =>
            provider === "google" ? authStartGoogle() : authStartGithub()
          );
        } else {
          await authStartWechat();
        }
        // round-137:系统浏览器打开授权页 → bridge 页 → kaya:// OS scheme
        // deep link 回 app;Rust 端完成登录后 emit auth:logged-in,
        // subscribeAuthEvents 收到后自动更新 snapshot。
      } catch (e) {
        showToast("error", t(loginErrorKey(String(e))));
      } finally {
        loginPendingRef.current = false;
        setBusyAction(null);
      }
    },
    [t]
  );

  const onUpgrade = useCallback(
    async (plan?: "monthly" | "yearly") => {
      try {
        setBusyAction(plan ?? "upgrade");
        await authOpenPricing(plan);
      } catch (e) {
        showToast("error", t(loginErrorKey(String(e))));
      } finally {
        setBusyAction(null);
      }
    },
    [t]
  );

  // 跳 website 用户中心(/console):订阅管理 + 订单历史。浏览器里未登录
  // 时网站自己会引导扫码登录(与定价页同一套 stash-resume)。
  const onOpenConsole = useCallback(async () => {
    try {
      setBusyAction("console");
      await authOpenConsole();
    } catch (e) {
      showToast("error", t(loginErrorKey(String(e))));
    } finally {
      setBusyAction(null);
    }
  }, [t]);

  const onRefresh = useCallback(async () => {
    try {
      setRefreshing(true);
      // store action:invoke 返回即 set snapshot,不单靠
      // auth:entitlement-updated 事件回灌(事件丢失 = UI 静默过期)。
      // 成功后的目录刷新由 chatModels 的权益签名订阅统一负责;这里
      // 不再显式 refresh(true),否则同一份回执会再打一次目录请求。
      await checkEntitlement();
      showToast("info", t("account.ctaRefresh"));
    } catch (e) {
      showToast("error", t(loginErrorKey(String(e))));
    } finally {
      setRefreshing(false);
    }
  }, [t, checkEntitlement]);

  const onCopyUserId = useCallback(async () => {
    if (!snapshot) return;
    try {
      await navigator.clipboard.writeText(snapshot.user_id);
      setCopied(true);
      if (copyTimerRef.current !== null) {
        window.clearTimeout(copyTimerRef.current);
      }
      copyTimerRef.current = window.setTimeout(() => {
        setCopied(false);
        copyTimerRef.current = null;
      }, 1500);
    } catch {
      // clipboard API 不可用(非安全上下文)时静默 —— user_id 本就可见可手选
    }
  }, [snapshot]);

  useEffect(() => {
    return () => {
      if (copyTimerRef.current !== null) {
        window.clearTimeout(copyTimerRef.current);
      }
    };
  }, []);

  const onSubmitToken = useCallback(async () => {
    if (tokenPending.current) return;
    const rt = refreshTokenInput.trim();
    if (!rt) {
      showToast("warning", t("account.advanced.refreshTokenLabel"));
      return;
    }
    const at = accessTokenInput.trim();
    tokenPending.current = true;
    try {
      setSubmittingToken(true);
      const snap =
        REGION === "intl"
          ? await authCompleteCallback(at, rt, manualProvider)
          : await authCompleteCallback(at, rt);
      useAuth.setState({
        snapshot: snap,
        lastFetchedAt: Date.now(),
        lastOAuthProvider: null,
      });
      setManualProvider("auto");
      showToast("info", t("account.advanced.success"));
      setAccessTokenInput("");
      setRefreshTokenInput("");
    } catch (e) {
      // 安全审查 Task 4:失败分支也清空 refreshTokenInput(此前仅成功
      // 分支清空)—— refresh_token 是长期凭证,失败后留在输入框里会被
      // 任何后续截屏/肩窥看到;accessTokenInput 是短 TTL 凭证,保留
      // 让用户可以修正后重试。
      setRefreshTokenInput("");
      // 已到达 Rust 的失败不在这里 toast:auth_complete_callback 的 Err
      // 分支无条件 emit auth:login-failed(auth_tauri.rs),listener
      // (auth.ts)已经 toast + 对账 snapshot,本地再 toast 是同文重复
      // (review minor)。已到达 Rust 的错误串 = refresh 管线三类:
      // unauthorized / network(含 "refresh envelope code={N}")/
      // Fatal("refresh rejected (no retry): {status}",loginErrorKey 落
      // auth_failed,按原始前缀识别)。只有 invoke 在到达 Rust 前失败
      // (IPC/序列化错误)时不产生事件,用户零反馈 —— 兜底 toast 一次。
      const msg = String(e);
      const key = loginErrorKey(msg);
      const reachedRust =
        key === "account.loginError.network" ||
        key === "account.loginError.unauthorized" ||
        msg.startsWith("refresh rejected") ||
        msg.startsWith("refresh envelope");
      if (!reachedRust) {
        showToast("error", t(key));
      }
    } finally {
      tokenPending.current = false;
      setSubmittingToken(false);
    }
  }, [accessTokenInput, refreshTokenInput, manualProvider, t]);

  const onLogout = useCallback(async () => {
    const ok = await askConfirm({ message: t("account.logoutConfirm") });
    if (!ok) return;
    try {
      await authLogout();
    } catch (e) {
      showToast("error", t(loginErrorKey(String(e))));
    }
  }, [t]);

  // Round-137 兜底:扫码后 kaya 没自动打开时,从浏览器登录完成页
  // (bridge 页) 的「复制登录令牌」按钮拿 refresh_token 粘到下面,
  // 走 auth_complete_callback 完成登录。⚠️ 不要从活跃 web session
  // 的 DevTools 复制 token —— kaya refresh 会 rotate 掉那个 session
  // 把网页端踢下线(spec §6.7)。
  //
  // 未登录视图也渲染(review 修复):该兜底的主用例就是「首次登录
  // 失败」——用户此时 snapshot=null,若只在已登录视图渲染,入口
  // 在它的设计场景里根本不可达。
  const advancedCard = (
    <div className="account-card" data-testid="account-advanced">
      <button
        className="ghost-btn advanced-toggle"
        onClick={() => setAdvancedOpen((v) => !v)}
        data-testid="account-advanced-toggle"
      >
        {advancedOpen ? "▼" : "▶"} {t("account.advanced.title")}
      </button>
      {advancedOpen && (
        <div className="advanced-content" data-testid="account-advanced-content">
          <h3>{t("account.advanced.manualTokenTitle")}</h3>
          <p className="hint">{t("account.advanced.manualTokenHint")}</p>
          <label className="form-row">
            <span>{t("account.advanced.accessTokenLabel")}</span>
            <textarea
              rows={3}
              value={accessTokenInput}
              disabled={submittingToken}
              onChange={(e) => setAccessTokenInput(e.target.value)}
              spellCheck={false}
              autoComplete="off"
              data-testid="account-advanced-access-token"
            />
          </label>
          <label className="form-row">
            <span>{t("account.advanced.refreshTokenLabel")}</span>
            <div className="input-with-btn">
              <input
                type={showRefreshToken ? "text" : "password"}
                value={refreshTokenInput}
                disabled={submittingToken}
                onChange={(e) => setRefreshTokenInput(e.target.value)}
                spellCheck={false}
                autoComplete="off"
                data-testid="account-advanced-refresh-token"
              />
              <button
                className="ghost-btn"
                onClick={() => setShowRefreshToken(!showRefreshToken)}
                data-testid="account-advanced-refresh-token-toggle"
              >
                {showRefreshToken ? t("llm.hide") : t("llm.show")}
              </button>
            </div>
          </label>
          {REGION === "intl" && (
            <label className="form-row">
              <span>{t("account.provider")}</span>
              <select
                value={manualProvider}
                disabled={submittingToken}
                onChange={(e) =>
                  setManualProvider(
                    e.target.value as "auto" | "google" | "github"
                  )
                }
                data-testid="account-advanced-provider"
              >
                <option value="auto">{t("account.advanced.providerAuto")}</option>
                <option value="google">{t("account.loggedInViaGoogle")}</option>
                <option value="github">{t("account.loggedInViaGithub")}</option>
              </select>
            </label>
          )}
          <div className="advanced-footer">
            <span className="hint account-env">
              {t("account.environment")}: {STAGING ? "staging" : "production"}
            </span>
            <button
              className="primary-btn"
              onClick={onSubmitToken}
              disabled={submittingToken || !refreshTokenInput.trim()}
              data-testid="account-advanced-submit"
            >
              {submittingToken
                ? t("account.advanced.submitting")
                : t("account.advanced.submit")}
            </button>
          </div>
        </div>
      )}
    </div>
  );

  // 未登录视图
  if (!snapshot) {
    return (
      <div className="settings-section account" data-testid="settings-account-logged-out">
        <div className="account-card account-login-card">
          <h3>{t("account.title")}</h3>
          <p className="hint">{t("account.loggedOut")}</p>
          <p className="hint">{t("account.loginHint")}</p>
          {REGION === "intl" ? (
            <div className="account-login-actions">
              <button
                className="oauth-login-btn"
                onClick={() => void onLogin("google")}
                disabled={busyAction === "login"}
                data-testid="account-login-google"
              >
                <GoogleIcon size={15} />
                <span>{t("account.loginGoogle")}</span>
              </button>
              <button
                className="oauth-login-btn"
                onClick={() => void onLogin("github")}
                disabled={busyAction === "login"}
                data-testid="account-login-github"
              >
                <GitHubIcon size={15} />
                <span>{t("account.loginGithub")}</span>
              </button>
            </div>
          ) : (
            <button
              className="primary-btn"
              onClick={() => void onLogin("wechat")}
              disabled={busyAction === "login"}
              data-testid="account-login-wechat"
            >
              {t("account.loginWechat")}
            </button>
          )}
          <p className="hint account-login-provider">
            {t(REGION === "intl" ? "account.loginProviderIntl" : "account.loginProvider")}
          </p>
        </div>
        {advancedCard}
      </div>
    );
  }

  // 已登录视图
  const planLabel = t(`account.plan.${snapshot.plan}`);
  const statusLabel = t(`account.status.${snapshot.status}`);

  // 「订阅有效但未覆盖 kaya 桌面端」(spec §12 风险行):服务端
  // has_access=false 但 expires_at 在未来 —— plan.apps 不含
  // 桌面端权益 / 环境错配。续费解决不了,主操作是刷新订阅 + 客服。
  const subscriptionNeverExpires = isNeverExpiresAt(snapshot.subscription_expires_at);
  const expiresAtMs =
    snapshot.subscription_expires_at && !subscriptionNeverExpires
      ? new Date(snapshot.subscription_expires_at).getTime()
      : null;
  const notCovered =
    snapshot.status === "expired" &&
    !snapshot.has_access &&
    expiresAtMs !== null &&
    expiresAtMs > Date.now();

  const pillClass =
    snapshot.status === "active"
      ? "status-pill status-pill--ok"
      : notCovered
        ? "status-pill status-pill--warn"
        : "status-pill status-pill--err";

  // trial 剩余天数(前端镜像 has_paid_access 逻辑;plan §1.4 提过前端这份要跟 Rust 同步)
  const trialDays =
    snapshot.plan === "trial" &&
    snapshot.trial_expires_at &&
    !isNeverExpiresAt(snapshot.trial_expires_at)
      ? Math.max(
          0,
          Math.ceil(
            (new Date(snapshot.trial_expires_at).getTime() - Date.now()) /
              86400000
          )
        )
      : null;

  const displayName = snapshot.nickname ?? snapshot.email ?? snapshot.user_id;
  const expiresDate = expiresAtMs ? formatLocalDate(expiresAtMs) : null;

  return (
    <div className="settings-section account" data-testid="settings-account-logged-in">
      <div className="account-card account-profile">
        <div className="account-avatar" aria-hidden>
          <PersonIcon size={20} />
        </div>
        <div className="account-profile-main">
          <div className="account-name">{displayName}</div>
          <div className="account-sub">
            {t("account.provider")}:{" "}
            {t(
              snapshot.provider === "google"
                ? "account.loggedInViaGoogle"
                : snapshot.provider === "github"
                  ? "account.loggedInViaGithub"
                  : "account.loggedInViaWechat"
            )}
          </div>
          <div className="account-sub account-uid-row">
            <code data-testid="account-user-id">{snapshot.user_id}</code>
            <button
              className="ghost-btn account-copy"
              onClick={onCopyUserId}
              data-testid="account-copy-user-id"
            >
              {copied ? t("account.copied") : t("account.copyUserId")}
            </button>
          </div>
        </div>
      </div>

      <div className="account-card" data-testid="account-subscription-card">
        <div className="account-card-title">
          <h3>{t("account.subscriptionTitle")}</h3>
          <span className={pillClass} data-testid="account-status-pill">
            {statusLabel}
          </span>
        </div>
        {/* 状态不再单独成行 —— 卡片标题的状态药丸已表达同一信息,
            此前 pill 与行内「状态」重复显示(审计批 4)。 */}
        <div className="account-rows">
          <span className="account-label">{t("account.planLabel")}</span>
          <span className="account-value">{planLabel}</span>
        </div>
        {snapshot.status === "active" && subscriptionNeverExpires && (
          <p className="account-note">{t("account.activeForever")}</p>
        )}
        {snapshot.status === "active" && !subscriptionNeverExpires && expiresDate && (
          <p className="account-note">
            {t("account.activeUntil", { date: expiresDate })}
          </p>
        )}
        {/* 已取消但仍在有效期:用户已退订,到期前仍可用 —— 复用
            activeUntil 插值表达「有效期至 X」。 */}
        {snapshot.status === "cancelled" &&
          expiresAtMs !== null &&
          expiresAtMs > Date.now() &&
          expiresDate && (
            <p className="account-note">
              {t("account.activeUntil", { date: expiresDate })}
            </p>
          )}
        {snapshot.status === "expired" && !notCovered && expiresDate && (
          <p className="account-note">
            {t("account.expiredOn", { date: expiresDate })}
          </p>
        )}
        {trialDays !== null && snapshot.status === "active" && (
          <p className="account-note">
            {t("account.trialDaysRemaining", { days: trialDays })}
          </p>
        )}

        {/* CTA:按状态分支。notCovered(订阅有效但未覆盖桌面端)不显示
            「立即续费」——续费解决不了 plan.apps 未包含桌面端权益的
            服务端配置,正确动作是刷新订阅 / 联系客服(app_log 里
            auth-refresh 行的 has_access / expires_at 是举证材料)。 */}
        <div className="account-cta">
          {notCovered ? (
            <p className="account-warning">{t("account.notCoveredWarning")}</p>
          ) : snapshot.status === "expired" ? (
            <>
              <p className="account-warning">{t("account.expiredWarning")}</p>
              <button
                className="primary-btn"
                onClick={() => onUpgrade("monthly")}
                disabled={busyAction !== null}
                data-testid="account-cta-renew"
              >
                {t("account.ctaRenew")}
              </button>
            </>
          ) : snapshot.plan === "trial" ? (
            <>
              <p className="account-warning">{t("account.trialWarningBanner")}</p>
              <button
                className="primary-btn"
                onClick={() => onUpgrade("monthly")}
                disabled={busyAction !== null}
                data-testid="account-cta-upgrade"
              >
                {t("account.ctaUpgrade")}
              </button>
            </>
          ) : snapshot.plan === "monthly" ? (
            <button
              className="ghost-btn"
              onClick={() => onUpgrade("yearly")}
              disabled={busyAction !== null}
              data-testid="account-cta-upgrade-yearly"
            >
              {t("account.ctaUpgradeToYearly")}
            </button>
          ) : null}
        </div>
        {/* 网页端管理入口对所有状态可见(含年付 —— 他们没有升级 CTA):
            订单历史 / 支付管理只在 website /console 提供(审计批 5)。 */}
        <button
          className="ghost-btn"
          onClick={onOpenConsole}
          disabled={busyAction !== null}
          data-testid="account-cta-manage-web"
        >
          {t("account.manageOnWeb")}
        </button>
      </div>

      <div className="account-actions">
        <button
          className="ghost-btn"
          onClick={onRefresh}
          disabled={refreshing}
          data-testid="account-cta-refresh"
        >
          {refreshing ? "..." : t("account.ctaRefresh")}
        </button>
        <button
          className="ghost-btn ghost-btn--danger"
          onClick={onLogout}
          disabled={busyAction !== null}
          data-testid="account-cta-logout"
        >
          {t("account.ctaLogout")}
        </button>
      </div>

      {advancedCard}
    </div>
  );
}
