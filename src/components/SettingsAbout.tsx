import { useTranslation } from "react-i18next";
import { AboutDialog } from "./AboutDialog";
import { useAppNavigation } from "./AppNavigation";
import { openExternalUrl } from "../lib/tauri";

export function SettingsAbout({ onCheckUpdate }: { onCheckUpdate?: () => void }) {
  const { t } = useTranslation(["settings", "common"]);
  const navigation = useAppNavigation();
  return <section className="settings-about">
    <AboutDialog open onClose={() => {}} presentation="page" />
    <div className="settings-about-actions">
      <button className="primary-btn" data-testid="about-check-update" disabled={!onCheckUpdate}
        onClick={onCheckUpdate}>{t("update.title")}</button>
      <button className="ghost-btn" onClick={() => void openExternalUrl("https://www.yunhouai.com/docs")}>
        {t("common:docs")}
      </button>
      <button className="ghost-btn" data-testid="about-open-logs"
        onClick={() => void navigation.navigate({ kind: "tool", page: "logs" }, { location: navigation.location })}>
        {t("tool.logs")}
      </button>
    </div>
  </section>;
}
