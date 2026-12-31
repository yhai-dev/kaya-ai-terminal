import { useState } from "react";
import { useTranslation } from "react-i18next";
import type { ModelRowDraft } from "./providerDraft";

export function ModelCandidatePicker({ rows, onAdd, onClose }: {
  rows: ModelRowDraft[];
  onAdd: (rows: ModelRowDraft[]) => void;
  onClose: () => void;
}) {
  const { t } = useTranslation("settings");
  const [query, setQuery] = useState("");
  const [selected, setSelected] = useState<Set<string>>(() => new Set());
  const selectedRows = rows.filter((row) => selected.has(row.id));
  const filtered = rows.filter((row) => row.id.toLowerCase().includes(query.trim().toLowerCase()));
  return <section data-testid="settings-model-candidates" aria-label={t("llm.modelCandidates")} className="settings-section">
    <p className="hint">{t("llm.modelCandidatesHint")}</p>
    <input type="search" aria-label={t("llm.modelCandidateSearch")} value={query} onChange={(event) => setQuery(event.target.value)} />
    {filtered.length === 0 && <p className="hint">{t("llm.noModelCandidates")}</p>}
    <div className="model-candidate-list">
      {filtered.map((row) => <label key={row.id}>
        <input type="checkbox" checked={selected.has(row.id)} onChange={(event) => {
          const checked = event.target.checked;
          setSelected((current) => {
            const next = new Set(current);
            if (checked) next.add(row.id); else next.delete(row.id);
            return next;
          });
        }} /> {row.id}
      </label>)}
    </div>
    <div className="settings-detail-actions">
      <button type="button" className="ghost-btn" onClick={onClose}>{t("llm.closeModelCandidates")}</button>
      <button type="button" className="primary-btn" data-testid="settings-model-candidates-add"
        disabled={selectedRows.length === 0} onClick={() => onAdd(selectedRows)}>{t("llm.addModelCandidates")}</button>
    </div>
  </section>;
}
