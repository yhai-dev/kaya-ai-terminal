import { useState } from "react";
import { useTranslation } from "react-i18next";
import { controlGrantRequest } from "../lib/tauri";

// 用户单独请求原生授权卡：不登记旧队列派发，不发送Agent正文或发起Chat。
export function AgentControlRequestButton({ paneId, compact = false }: { paneId: string; compact?: boolean }) {
  const { t } = useTranslation("chat");
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState<"requested" | "granted" | "failed" | null>(null);
  return <span className={`agent-control-request${compact ? " agent-control-request--compact" : ""}`} data-result={result ?? ""}>
    <button type="button" className={compact ? "agents-card-config" : "ghost-btn"} disabled={busy} title={result ? t(`workControl.${result}`) : t("workControl.request")} aria-label={t("workControl.request")}
      onClick={(event) => {
        event.stopPropagation();
        if (busy) return;
        setBusy(true); setResult(null);
        void controlGrantRequest(paneId).then((value) => {
          setResult(value === "already_granted" ? "granted" : value === "emitted" || value === "already_pending" ? "requested" : "failed");
        }).catch(() => setResult("failed")).finally(() => setBusy(false));
      }}>{compact ? "🔒" : t("workControl.request")}</button>
    {result && <span role="status">{t(`workControl.${result}`)}</span>}
  </span>;
}
