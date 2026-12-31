// Round-130: Chat 顶部 trial 倒计时条幅
//
// spec §6.7：trial 剩 ≤ 2 天时显示「试用还剩 X 天，升级以免中断」小条幅。
// 不阻塞输入 —— 紧贴 chat composer 上面。
//
// 注意：trial 完全过期（X = 0 或负）时由 ChatAuthGate 整体锁定 chat input，
// 这里只显示「还没到期但快到期」的中间态。

import { useTranslation } from "react-i18next";
import { useAuth, loginErrorKey } from "../lib/auth";
import { authOpenPricing } from "../lib/tauri";
import { showToast } from "../lib/toast";

const TRIAL_BANNER_THRESHOLD_DAYS = 2;

export function ChatTrialBanner() {
  const { t } = useTranslation("settings");
  const snapshot = useAuth((s) => s.snapshot);

  if (!snapshot) return null;
  if (snapshot.plan !== "trial") return null;
  if (snapshot.status !== "active") return null;
  if (!snapshot.trial_expires_at) return null;

  const expiresAt = new Date(snapshot.trial_expires_at).getTime();
  const now = Date.now();
  const msLeft = expiresAt - now;
  if (msLeft <= 0) return null; // 已过期 — ChatAuthGate 锁定

  const daysLeft = Math.ceil(msLeft / 86400000);
  if (daysLeft > TRIAL_BANNER_THRESHOLD_DAYS) return null;

  return (
    <div className="chat-trial-banner" data-testid="chat-trial-banner">
      <span>
        {t("account.trialDaysRemaining", { days: daysLeft })}
      </span>
      <button
        className="primary-btn banner-cta"
        onClick={() => {
          // 浏览器打不开时给用户反馈(原静默吞错,点击零响应)。
          void authOpenPricing("monthly").catch((e) => {
            showToast("error", t(loginErrorKey(String(e))));
          });
        }}
        data-testid="chat-trial-banner-upgrade"
      >
        {t("account.ctaUpgrade")}
      </button>
    </div>
  );
}
