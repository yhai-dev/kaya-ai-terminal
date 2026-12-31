import i18n from "i18next";

/**
 * `entitlement:` 门禁错误 → 用户友好文案（纯 i18n 映射，无 Tauri / store 依赖，
 * 可被 `llmEventListener` / `turnRecoveryDisplay` 静态引入而不提前加载 `auth.ts`）。
 * 统一引导登录或订阅/续费，不提供免费切 BYOK 绕过文案。
 */
export function entitlementFriendlyText(detail: string): string {
  const reason = detail.replace(/^entitlement:\s*/, "");
  const feature = /feature=(\w+)/.exec(reason)?.[1] ?? null;
  if (reason === "not logged in") {
    return i18n.t("settings:gate.loginRequired");
  }
  if (reason.startsWith("subscription required")) {
    return feature === "builtin_chat"
      ? i18n.t("settings:gate.builtinRequiresSubscription")
      : i18n.t("settings:gate.subscriptionRequired");
  }
  if (reason.startsWith("subscription expired")) {
    return i18n.t("settings:gate.subscriptionExpiredByok");
  }
  if (reason.startsWith("session expired")) {
    return i18n.t("settings:gate.sessionExpired");
  }
  if (reason.startsWith("session rotated")) {
    return i18n.t("settings:gate.sessionRotated");
  }
  return i18n.t("settings:gate.unauthorized");
}
