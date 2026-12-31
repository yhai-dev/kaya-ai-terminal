import { useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { type AppLocation, type SettingsPage, settingsGroups } from "../lib/appNavigation";
import { useAppNavigation } from "./AppNavigation";
import { SettingsModels } from "./SettingsModels";
import { SettingsAgents } from "./SettingsAgents";
import { SettingsGateway } from "./SettingsGateway";
import { SettingsOutputProtection } from "./SettingsOutputProtection";
import { SettingsProxy } from "./SettingsProxy";
import { SettingsChannel } from "./SettingsChannel";
import { SettingsRemote } from "./SettingsRemote";
import { SettingsPeer } from "./SettingsPeer";
import { SettingsAccount } from "./SettingsAccount";
import { SettingsDataSharing } from "./SettingsDataSharing";
import { SettingsShortcuts } from "./SettingsShortcuts";
import { SettingsTerminal } from "./SettingsTerminal";
import { SettingsSearch } from "./SettingsSearch";
import { SettingsExecution } from "./SettingsExecution";
import { CodexMemory } from "./CodexMemory";
import { CoordinationProactivitySettings } from "./CoordinationProactivitySettings";
import { MenuIcon } from "./icons";
import { SettingsAbout } from "./SettingsAbout";
import { useCategoryDrawer } from "./useCategoryDrawer";

type SettingsLocation = Extract<AppLocation, { kind: "settings" }>;

/** 设置面唯一渲染入口:当前位置由 AppNavigation 单 controller 持有(App.tsx),
 *  本组件不建第二个 controller、也不挂第二个 UnsavedChangesDialog ——
 *  草稿确认面与 pending resolver 由 App 唯一持有。 */
export function Settings({ location, onCheckUpdate }: {
  location: SettingsLocation;
  onCheckUpdate?: () => void;
}) {
  const { t } = useTranslation("settings");
  const navigation = useAppNavigation();
  const [query, setQuery] = useState("");
  const { open: drawerOpen, setOpen: setDrawerOpen, toggleRef, drawerRef } = useCategoryDrawer(location.page);
  const modelTarget = useMemo(() => location.providerId
    ? { providerId: location.providerId, modelId: location.modelId } : undefined, [location]);
  const queryText = query.trim().toLocaleLowerCase();
  const groups = settingsGroups.map((group) => ({
    ...group,
    pages: group.pages.filter((page) =>
      `${t(`tab.${page}`)} ${t(`navigation.aliases.${page}`)}`.toLocaleLowerCase().includes(queryText)),
  })).filter((group) => group.pages.length > 0);
  const navigate = async (page: SettingsPage) => {
    if (await navigation.navigate({ kind: "settings", page })) setDrawerOpen(false);
  };
  return <section className="settings-surface" data-app-surface="settings">
    <div className="settings-window">
      <header className="settings-header">
        <button className="ghost-btn settings-return" data-testid="settings-close" onClick={() => void navigation.back()}>
          <span aria-hidden="true">←</span> {navigation.backLocation?.kind === "settings"
            ? t("navigation.backTo", { page: t(`tab.${navigation.backLocation.page}`) })
            : t("navigation.backWorkspace")}
        </button>
        <h2 tabIndex={-1} data-surface-heading>{t("title")}</h2>
        <button ref={toggleRef} className="icon-btn settings-nav-toggle" aria-label={t("navigation.categories")}
          title={t("navigation.categories")} aria-expanded={drawerOpen} onClick={() => setDrawerOpen(!drawerOpen)}>
          <MenuIcon />
        </button>
      </header>
      <div className="settings-layout">
        {drawerOpen && <button className="settings-nav-backdrop" aria-label={t("navigation.closeCategories")}
          onClick={() => setDrawerOpen(false)} />}
        <aside ref={drawerRef} tabIndex={-1} data-navigation-overlay={drawerOpen ? true : undefined}
          className={`settings-navigation${drawerOpen ? " is-open" : ""}`}>
          <div className="settings-search">
            <input type="search" aria-label={t("navigation.search")} placeholder={t("navigation.search")}
              value={query} onChange={(event) => setQuery(event.target.value)} />
          </div>
          <nav className="settings-nav" data-testid="settings-nav" aria-label={t("title")}>
            {groups.map((group) => <div className="settings-nav-group" key={group.id} data-testid={`settings-nav-group-${group.id}`}>
              <div className="settings-nav-group-title">{t(`group.${group.id}`)}</div>
              {group.pages.map((page) => <button key={page} data-testid={`settings-nav-${page}`}
                className={`settings-nav-item${page === location.page ? " active" : ""}`}
                aria-current={page === location.page ? "page" : undefined} onClick={() => void navigate(page)}>
                {t(`tab.${page}`)}
              </button>)}
            </div>)}
            {!groups.length && <p className="hint settings-search-empty" data-testid="settings-search-empty">{t("navigation.noResults")}</p>}
          </nav>
        </aside>
        <div className="modal-body settings-content" key={location.page} inert={drawerOpen}>
          {location.page === "models" && <SettingsModels target={modelTarget} />}
          {location.page === "agents" && <SettingsAgents
            initialAgentId={location.agentId}
            onGoModels={(target, agentId) => void navigation.navigate(
              { kind: "settings", page: "models", ...target },
              { location: { ...location, agentId } },
            )}
            onCloseModal={() => void navigation.navigate({ kind: "workspace" })} />}
          {location.page === "gateway" && <SettingsGateway />}
          {location.page === "output-protection" && <SettingsOutputProtection />}
          {location.page === "data-sharing" && <SettingsDataSharing />}
          {location.page === "execution" && <SettingsExecution />}
          {location.page === "search" && <SettingsSearch />}
          {location.page === "memory-preferences" && <CodexMemory preferencesOnly />}
          {location.page === "coordination" && <CoordinationProactivitySettings />}
          {location.page === "proxy" && <SettingsProxy />}
          {location.page === "channel" && <SettingsChannel />}
          {location.page === "remote" && <SettingsRemote />}
          {location.page === "peer" && <SettingsPeer />}
          {location.page === "appearance-terminal" && <SettingsTerminal />}
          {location.page === "shortcuts" && <SettingsShortcuts />}
          {location.page === "account" && <SettingsAccount />}
          {location.page === "about" && <SettingsAbout onCheckUpdate={onCheckUpdate} />}
        </div>
      </div>
    </div>
  </section>;
}
