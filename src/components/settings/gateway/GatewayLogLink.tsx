import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { gatewayLogPath, openGatewayLog, type GatewayLogKind } from "../../../lib/gatewayPrivacy";
import { toast } from "../../../lib/toast";

interface GatewayLogLinkProps {
  kind: GatewayLogKind;
  testId: string;
}

export default function GatewayLogLink({ kind, testId }: GatewayLogLinkProps) {
  const { t } = useTranslation("settings");
  const [busy, setBusy] = useState(false);
  const [path, setPath] = useState<string | null>(null);
  const busyRef = useRef(false);
  useEffect(() => {
    let active = true;
    setPath(null);
    void gatewayLogPath(kind).then(value => { if (active) setPath(value); }).catch(() => {});
    return () => { active = false; };
  }, [kind]);

  const open = async () => {
    if (busyRef.current) return;
    busyRef.current = true;
    setBusy(true);
    try {
      await openGatewayLog(kind);
    } catch (error) {
      toast.error(t(String(error).includes("gateway_log_not_found") ? "gatewayPrivacy.logNotFound" : "gatewayPrivacy.logOpenFailed"));
    } finally {
      busyRef.current = false;
      setBusy(false);
    }
  };

  return (
    <div className="privacy-log-source">
      <button type="button" className="ghost-btn" disabled={busy} onClick={() => void open()} data-testid={testId}>
        {t(`gatewayPrivacy.openLog.${kind}`)}
      </button>
      <code data-testid={`${kind}-log-path`}>{path ?? t("gatewayPrivacy.logPathUnavailable")}</code>
    </div>
  );
}
