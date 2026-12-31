import { useTranslation } from "react-i18next";
import { useAuth } from "../lib/auth";
import { useStore } from "../lib/store";
import { useOptionalAppNavigation } from "./AppNavigation";
import { UsageUploadCard } from "./UsageUploadCard";

export function SettingsDataSharing() {
  const { t } = useTranslation("settings");
  const snapshot = useAuth((s) => s.snapshot);
  const enabled = useStore((s) => s.analyticsEnabled);
  const setEnabled = useStore((s) => s.setAnalyticsEnabled);
  const navigation = useOptionalAppNavigation();
  return <section className="settings-section" data-testid="settings-data-sharing-panel">
    <h3>{t("tab.data-sharing")}</h3>
    <div data-testid="settings-analytics">
      <label className="form-row-checkbox">
        <input type="checkbox" checked={enabled} onChange={(event) => setEnabled(event.target.checked)}
          data-testid="settings-analytics-enabled" />
        {t("analytics.enabled")}
      </label>
      <p className="hint">{t("analytics.hint")}</p>
    </div>
    {snapshot ? <UsageUploadCard key={snapshot.user_id} /> : <div className="settings-login-required">
      <h3>{t("account.usageUpload.title")}</h3>
      <button className="ghost-btn" onClick={() => void navigation?.navigate(
        { kind: "settings", page: "account" }, { location: { kind: "settings", page: "data-sharing" } })}>
        {t("tab.account")}
      </button>
    </div>}
  </section>;
}
