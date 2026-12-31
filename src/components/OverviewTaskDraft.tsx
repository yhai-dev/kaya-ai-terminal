import { useState } from "react";
import { useTranslation } from "react-i18next";
import { useDrafts } from "../lib/overviewTaskDraft";

export function OverviewTaskDraft({ paneId }: { paneId: string }) {
  const { t } = useTranslation("terminal");
  const draft = useDrafts(s => s[paneId]);
  const [result, setResult] = useState<"copied" | "failed" | null>(null);
  if (!draft) return null;
  async function copy() {
    if (!draft || useDrafts.getState()[paneId] !== draft) return;
    try {
      await navigator.clipboard.writeText(draft.text);
      setResult("copied");
    } catch {
      setResult("failed");
    }
  }
  return <div className="overview-task-draft">
    <span>{t("initialTask.unsent")}</span>
    <textarea readOnly rows={1} value={draft.text} aria-label={t("initialTask.label")} />
    <button type="button" className="ghost-btn" data-testid="copy-initial-task" onClick={copy}>
      {t("initialTask.copy")}
    </button>
    <button type="button" className="ghost-btn" data-testid="clear-initial-task" onClick={draft.discard}>
      {t("initialTask.clear")}
    </button>
    {result && <span role={result === "failed" ? "alert" : "status"}>{t("initialTask." + result)}</span>}
  </div>;
}
