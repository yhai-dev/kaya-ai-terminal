import { useTranslation } from "react-i18next";
import { toolGroups, type ToolPage } from "../lib/appNavigation";
import { useAppNavigation } from "./AppNavigation";
import { TaskPanel } from "./TaskPanel";
import { SettingsSchedules } from "./SettingsSchedules";
import { CoordinationRulesView } from "./CoordinationRulesView";
import { CodexMemory } from "./CodexMemory";
import { SettingsAudit } from "./SettingsAudit";
import { SettingsLogs } from "./SettingsLogs";
import UsageStatsView from "./settings/models/UsageStatsView";
import PrivacyStatsView from "./settings/gateway/PrivacyStatsView";
import { MenuIcon } from "./icons";
import { useCategoryDrawer } from "./useCategoryDrawer";

export function ToolsView({ page }: { page: ToolPage }) {
  const { t } = useTranslation("settings");
  const navigation = useAppNavigation();
  const { open: drawerOpen, setOpen: setDrawerOpen, toggleRef, drawerRef } = useCategoryDrawer(page);
  return <section className="settings-surface" data-app-surface="tool">
    <div className="settings-window">
      <header className="settings-header">
        <button className="ghost-btn settings-return" onClick={() => void navigation.back()}>
          <span aria-hidden="true">←</span> {t("navigation.backWorkspace")}
        </button>
        <h2 tabIndex={-1} data-surface-heading>{t(`tool.${page}`)}</h2>
        <button ref={toggleRef} className="icon-btn settings-nav-toggle" aria-label={t("tools.title")}
          title={t("tools.title")} aria-expanded={drawerOpen} onClick={() => setDrawerOpen(!drawerOpen)}>
          <MenuIcon />
        </button>
      </header>
      <div className="settings-layout">
        {drawerOpen && <button className="settings-nav-backdrop" aria-label={t("navigation.closeCategories")}
          onClick={() => setDrawerOpen(false)} />}
        <aside ref={drawerRef} tabIndex={-1} data-navigation-overlay={drawerOpen ? true : undefined}
          className={`settings-navigation${drawerOpen ? " is-open" : ""}`}>
          <nav className="settings-nav" aria-label={t("tools.title")}>
            {toolGroups.map((group) => <div className="settings-nav-group" key={group.id}>
              <div className="settings-nav-group-title">{t(`tools.${group.id}`)}</div>
              {group.pages.map((target) => <button key={target}
                className={`settings-nav-item${target === page ? " active" : ""}`}
                aria-current={target === page ? "page" : undefined} onClick={() => {
                  void navigation.navigate({ kind: "tool", page: target }).then((ok) => { if (ok) setDrawerOpen(false); });
                }}>{t(`tool.${target}`)}</button>)}
            </div>)}
          </nav>
        </aside>
        <div className="modal-body settings-content tools-content" key={page} inert={drawerOpen}
          data-testid="tool-content" data-tool-page={page}>
          {page === "tasks" && <TaskPanel presentation="page" />}
          {page === "schedules" && <SettingsSchedules />}
          {page === "coordination-rules" && <CoordinationRulesView />}
          {page === "memory" && <CodexMemory />}
          {page === "usage" && <UsageStatsView />}
          {page === "audit" && <SettingsAudit />}
          {page === "gateway-privacy" && <PrivacyStatsView />}
          {page === "logs" && <SettingsLogs />}
        </div>
      </div>
    </div>
  </section>;
}
