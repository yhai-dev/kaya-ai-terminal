// Round-130: 顶栏右上 account chip
//
// 显示当前登录状态。点击：
// - 未登录：唤起登录(cn 微信扫码；intl 打开账户设置选择 Google / GitHub)
// - 已登录：调 onOpenSettings 打开 Settings → 账户 tab
//
// 登录动作:cn 直接调 authStartWechat；intl 同时支持 Google 与 GitHub，
// 未登录/待定态点击打开 Settings → 账户页选择登录方式。
//
// 图标:已登录是统一的人形剪影(此前显示昵称首字母 —— 用户昵称首字
// 如「田」在 28px 圆里像个 2x2 网格图标,认不出是账户入口)。
// 2026-08-14: 未登录/待定态也统一为 PersonIcon(顶栏 icon 化),登录状态
// 文案收敛到 title/aria-label tooltip。

import { useTranslation } from "react-i18next";
import { useAuth, loginErrorKey } from "../lib/auth";
import { authStartWechat, REGION } from "../lib/tauri";
import { showToast } from "../lib/toast";
import { PersonIcon } from "./icons";

export function AccountChip({
  onOpenSettings,
}: {
  onOpenSettings: () => void;
}) {
  const { t } = useTranslation("settings");
  const snapshot = useAuth((s) => s.snapshot);
  const settled = useAuth((s) => s.settled);

  // 2026-08-04 review:占位**可点击**(此前 null → disabled)—— 用户反馈
  // keychain Deny 后 icon 长时间消失 / 第一次 Deny 后退避间隔内按钮无响应。
  // 可点即走登录流程(authStartWechat),无妨;落定后照常翻真态。
  // 接受的取舍(显式声明):boot 链落定前已登录用户会看到中性「确认登录
  // 状态…」chip(而非真态),在线时亚秒级、断网退避时最长 ~31min —— 好过
  // 「Deny 后长时间无登录入口」。文案用中性 pending(不写「未登录」),
  // 避免已登录用户 boot 时闪现「未登录」误导。
  if (!snapshot && !settled) {
    return (
      <button
        className="account-chip account-chip--logged-out"
        data-testid="account-chip-pending"
        onClick={async () => {
          if (REGION === "intl") {
            onOpenSettings();
            return;
          }
          try {
            await authStartWechat();
          } catch (e) {
            showToast("error", t(loginErrorKey(String(e))));
          }
        }}
        title={t("account.pending")}
        aria-label={t("account.pending")}
      >
        <PersonIcon />
      </button>
    );
  }

  if (!snapshot) {
    return (
      <button
        className="account-chip account-chip--logged-out"
        data-testid="account-chip-logged-out"
        onClick={async () => {
          if (REGION === "intl") {
            onOpenSettings();
            return;
          }
          try {
            await authStartWechat();
          } catch (e) {
            showToast("error", t(loginErrorKey(String(e))));
          }
        }}
        title={t(REGION === "intl" ? "account.loginIntl" : "account.loginWechat")}
        aria-label={t(REGION === "intl" ? "account.loginIntl" : "account.loginWechat")}
      >
        <PersonIcon />
      </button>
    );
  }

  const displayLabel = snapshot.nickname ?? snapshot.email ?? snapshot.user_id;

  return (
    <button
      className="account-chip account-chip--logged-in"
      data-testid="account-chip-logged-in"
      onClick={onOpenSettings}
      title={`${displayLabel} (${t("account.title")})`}
      aria-label={`${displayLabel} (${t("account.title")})`}
    >
      <PersonIcon />
    </button>
  );
}
