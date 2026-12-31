import { useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { useStore, type SearchProvider } from "../lib/store";
import { SECRET_KEY_SEARCH_API_KEY_TAVILY, secretDelete, secretSet } from "../lib/secrets";
import { searchSetConfig, searchTestConnection } from "../lib/llmClient";
import { toast } from "../lib/toast";
import { useScopedDraft } from "./AppNavigation";
import { SettingsDetailPage } from "./SettingsDetailPage";

const sameSearch = (a: SearchProvider, b: SearchProvider) =>
  a.apiKey === b.apiKey && a.searchEnabled === b.searchEnabled && a.extractEnabled === b.extractEnabled;

export function SettingsSearch() {
  const { t } = useTranslation("settings");
  const [draft, setDraft] = useState<SearchProvider>(() =>
    useStore.getState().searchProviders.find((p) => p.provider === "tavily")
      ?? { provider: "tavily", apiKey: "", searchEnabled: false, extractEnabled: false });
  const [saved, setSaved] = useState(draft);
  const [showKey, setShowKey] = useState(false);
  const [saving, setSaving] = useState(false);
  const savingRef = useRef(false);
  const [testing, setTesting] = useState(false);
  const testingRef = useRef(false);
  const save = async (): Promise<boolean> => {
    if (savingRef.current) return false;
    savingRef.current = true;
    setSaving(true);
    try {
      try {
        if (draft.apiKey) await secretSet(SECRET_KEY_SEARCH_API_KEY_TAVILY, draft.apiKey);
        else await secretDelete(SECRET_KEY_SEARCH_API_KEY_TAVILY);
      } catch {
        toast.warning(t("keychainWriteFailed"));
        return false;
      }
      await searchSetConfig({
        tavily_api_key: draft.apiKey || null,
        tavily_search_enabled: !!draft.apiKey && draft.searchEnabled,
        tavily_extract_enabled: !!draft.apiKey && draft.extractEnabled,
      });
      useStore.getState().setSearchProviders(draft.apiKey ? [draft] : []);
      setSaved(draft);
      toast.info(t("navigation.saved"));
      return true;
    } catch {
      toast.error(t("navigation.saveFailed"));
      return false;
    } finally {
      savingRef.current = false;
      setSaving(false);
    }
  };
  useScopedDraft({
    id: "settings:search", label: t("tab.search"),
    isDirty: () => !sameSearch(draft, saved), isSaving: () => savingRef.current,
    save, discard: () => setDraft(saved),
  });
  const test = async () => {
    if (testingRef.current || !draft.apiKey) return;
    testingRef.current = true;
    setTesting(true);
    try {
      await searchTestConnection({ tavily_api_key: draft.apiKey });
      toast.info(t("search.testSuccess"));
    } catch {
      toast.error(t("navigation.connectionFailed"));
    } finally {
      testingRef.current = false;
      setTesting(false);
    }
  };
  return <SettingsDetailPage title={t("tab.search")} actions={
    <button className="primary-btn" disabled={saving} onClick={() => void save()} data-testid="settings-save">{t("save")}</button>
  }>
    <p className="hint">{t("search.hint")}</p>
    <div className="form-row">
      <label htmlFor="tavily-api-key">{t("search.apiKey")}</label>
      <div className="input-with-btn">
        <input id="tavily-api-key" type={showKey ? "text" : "password"} value={draft.apiKey} disabled={saving}
          onChange={(event) => setDraft({ ...draft, apiKey: event.target.value })}
          placeholder={t("search.apiKeyPlaceholder")} data-testid="settings-tavily-api-key" />
        <button type="button" className="ghost-btn" onClick={() => setShowKey(!showKey)}>{showKey ? t("llm.hide") : t("llm.show")}</button>
      </div>
      <button className="ghost-btn" data-testid="settings-tavily-test" disabled={testing || saving || !draft.apiKey} onClick={() => void test()}>
        {testing ? t("search.testing") : t("search.testConnection")}
      </button>
    </div>
    <div className="form-row">
      <label className="form-row-checkbox">
        <input type="checkbox" checked={draft.searchEnabled} disabled={saving} data-testid="settings-tavily-search-enabled"
          onChange={(event) => setDraft({ ...draft, searchEnabled: event.target.checked })} />
        {t("search.searchEnabled")}
      </label>
    </div>
    <div className="form-row">
      <label className="form-row-checkbox">
        <input type="checkbox" checked={draft.extractEnabled} disabled={saving} data-testid="settings-tavily-extract-enabled"
          onChange={(event) => setDraft({ ...draft, extractEnabled: event.target.checked })} />
        {t("search.extractEnabled")}
      </label>
    </div>
  </SettingsDetailPage>;
}
