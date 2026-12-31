import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { useStore } from "../lib/store";
import { onAgentTaskDone } from "../lib/agentTaskState";
import {
  fetchCodexRuntimeStatus,
  type CodexRuntimeStatus,
} from "../lib/codexRuntime";
import { SettingsDetailPage } from "./SettingsDetailPage";
import { useOptionalAppNavigation } from "./AppNavigation";

export function SettingsExecution() {
  const { t } = useTranslation("settings");
  const decisionEnabled = useStore((s) => s.llm.decisionEnabled);
  const commanderConfirmMode = useStore((s) => s.commanderConfirmMode);
  const navigation = useOptionalAppNavigation();
  const [codexStatus, setCodexStatus] = useState<CodexRuntimeStatus | null>(null);
  const [codexStatusFailed, setCodexStatusFailed] = useState(false);
  const statusReqGenRef = useRef(0);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      statusReqGenRef.current += 1;
    };
  }, []);

  const refreshCodexStatus = useCallback(() => {
    const gen = ++statusReqGenRef.current;
    void fetchCodexRuntimeStatus()
      .then((res) => {
        if (!mountedRef.current || gen !== statusReqGenRef.current) return;
        if (res && typeof res === "object" && typeof res.reason_code === "string") {
          setCodexStatus(res);
          setCodexStatusFailed(false);
        } else {
          setCodexStatus(null);
          setCodexStatusFailed(true);
        }
      })
      .catch(() => {
        if (!mountedRef.current || gen !== statusReqGenRef.current) return;
        setCodexStatus(null);
        setCodexStatusFailed(true);
      });
  }, []);

  useEffect(() => {
    refreshCodexStatus();
  }, [refreshCodexStatus]);

  useEffect(() => onAgentTaskDone((event) => {
    if (event.agent_id === "codex") refreshCodexStatus();
  }), [refreshCodexStatus]);

  useEffect(() => {
    const onFocus = () => refreshCodexStatus();
    const onVisibility = () => {
      if (document.visibilityState === "visible") refreshCodexStatus();
    };
    window.addEventListener("focus", onFocus);
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      window.removeEventListener("focus", onFocus);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [refreshCodexStatus]);

  const codexStatusCode = codexStatus
    ? codexStatus.reason_code
    : codexStatusFailed
      ? "unavailable"
      : "loading";

  const codexStatusText = (() => {
    if (!codexStatus) {
      return codexStatusFailed
        ? t("llm.codexStatus.unavailable")
        : t("llm.codexStatus.loading");
    }
    switch (codexStatus.reason_code) {
      case "ready":
        return t("llm.codexStatus.ready", {
          version: codexStatus.pinned_version || "bundled",
          active: codexStatus.active_domains,
          max: codexStatus.max_domains,
        });
      case "gateway_unavailable":
        return t("llm.codexStatus.gateway_unavailable");
      case "platform_unsupported":
        return t("llm.codexStatus.platform_unsupported");
      case "codex_path_blocked":
        return t("llm.codexStatus.codex_path_blocked");
      case "sidecar_missing":
        return t("llm.codexStatus.sidecar_missing");
      case "sidecar_hash_mismatch":
        return t("llm.codexStatus.sidecar_hash_mismatch");
      default:
        return t("llm.codexStatus.unavailable");
    }
  })();

  return <SettingsDetailPage title={t("tab.execution")}>
    <div className="form-row">
      <label className="form-row-checkbox">
        <input type="checkbox" checked={decisionEnabled} data-testid="settings-decision-layer"
          onChange={(event) => useStore.getState().setDecisionEnabled(event.target.checked)} />
        {t("llm.decisionLayer")}
      </label>
      <p className="hint hint--sub" data-testid="settings-decision-layer-desc">{t("llm.decisionLayerDesc")}</p>
    </div>
    <div className="form-row">
      <label htmlFor="settings-commander-confirm">{t("llm.commanderConfirm")}</label>
      <select id="settings-commander-confirm" value={commanderConfirmMode} data-testid="settings-commander-confirm"
        onChange={(event) => useStore.getState().setCommanderConfirmMode(event.target.value as "ask" | "auto")}>
        <option value="ask">{t("llm.commanderConfirmAsk")}</option>
        <option value="auto">{t("llm.commanderConfirmAuto")}</option>
      </select>
      <p className="hint hint--sub" data-testid="settings-commander-confirm-desc">{t("llm.commanderConfirmDesc")}</p>
    </div>
    <div className="form-row">
      <strong>{t("llm.codexRuntime")}</strong>
      <p className="hint hint--sub" data-testid="settings-codex-runtime-desc">{t("llm.codexRuntimeDesc")}</p>
      <p
        className="hint hint--sub settings-codex-status"
        data-testid="settings-codex-runtime-status"
        data-status-code={codexStatusCode}
      >
        <span>{codexStatusText}</span>
        {codexStatus?.reason_code === "gateway_unavailable" && navigation && (
          <button
            type="button"
            className="ghost-btn settings-inline-action"
            data-testid="settings-codex-open-gateway"
            onClick={() =>
              void navigation.navigate(
                { kind: "settings", page: "gateway" },
                { location: { kind: "settings", page: "execution" } },
              )
            }
          >
            {t("llm.codexStatus.openGateway")}
          </button>
        )}
      </p>
    </div>
  </SettingsDetailPage>;
}
