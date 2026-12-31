import { useTranslation } from "react-i18next";
import type { CodexPermissionModeWire, CodexReasoningEffortWire } from "../lib/llmClient";
import { useStore } from "../lib/store";

const PERMISSION_OPTIONS: CodexPermissionModeWire[] = [
  "ask_workspace", "auto_workspace", "full_access", "read_only",
];
const REASONING_OPTIONS: CodexReasoningEffortWire[] = [
  "auto", "low", "medium", "high", "xhigh",
];

/** 原生 Codex 工具栏控制项，严格受后端 `native_capabilities_enabled === true` 门控。 */
export function CodexNativeControls({ disabled }: { disabled: boolean }) {
  const { t } = useTranslation("chat");
  const enabled = useStore((s) => s.codexRuntimeStatus?.native_capabilities_enabled === true);
  const permissionMode = useStore((s) => s.codexPermissionMode);
  const collaborationMode = useStore((s) => s.codexCollaborationMode);
  const reasoningEffort = useStore((s) => s.codexReasoningEffort);
  const allowExternalEcosystem = useStore((s) => s.codexAllowExternalEcosystem);
  const setPermissionMode = useStore((s) => s.setCodexPermissionMode);
  const setCollaborationMode = useStore((s) => s.setCodexCollaborationMode);
  const setReasoningEffort = useStore((s) => s.setCodexReasoningEffort);
  const setAllowExternalEcosystem = useStore((s) => s.setCodexAllowExternalEcosystem);

  if (!enabled) return null;

  const isReadOnly = permissionMode === "read_only";
  const effectiveEcosystem = !isReadOnly && allowExternalEcosystem;
  const isPlan = collaborationMode === "plan";

  return (
    <div className="codex-native-controls" role="group"
      aria-label={t("codexNative.controls.groupLabel")} data-testid="codex-native-controls">
      <select className="codex-native-select" data-testid="codex-permission-select"
        aria-label={t("codexNative.controls.permissionLabel")}
        title={t("codexNative.controls.permissionLabel")}
        disabled={disabled} value={permissionMode}
        onChange={(e) => setPermissionMode(e.target.value as CodexPermissionModeWire)}>
        {PERMISSION_OPTIONS.map((mode) => (
          <option key={mode} value={mode}>{t(`codexNative.controls.permissions.${mode}`)}</option>
        ))}
      </select>
      <button type="button" role="switch" aria-checked={effectiveEcosystem}
        aria-label={t("codexNative.controls.ecosystemLabel")}
        title={t(isReadOnly ? "codexNative.controls.ecosystemDisabledReadOnly" : "codexNative.controls.ecosystemTooltip")}
        className={`composer-runtime-pill codex-native-toggle${effectiveEcosystem ? " active" : ""}`}
        data-testid="codex-ecosystem-toggle" disabled={disabled || isReadOnly}
        onClick={() => setAllowExternalEcosystem(!effectiveEcosystem)}>
        {t("codexNative.controls.ecosystemShort")}
      </button>
      <button type="button" aria-pressed={isPlan}
        aria-label={t("codexNative.controls.collaborationLabel")}
        title={t("codexNative.controls.collaborationTooltip")}
        className={`composer-runtime-pill codex-native-toggle${isPlan ? " active" : ""}`}
        data-testid="codex-collab-toggle" disabled={disabled}
        onClick={() => setCollaborationMode(isPlan ? "default" : "plan")}>
        {t(isPlan ? "codexNative.controls.collaboration.plan" : "codexNative.controls.collaboration.default")}
      </button>
      <select className="codex-native-select" data-testid="codex-reasoning-select"
        aria-label={t("codexNative.controls.reasoningLabel")}
        title={t("codexNative.controls.reasoningLabel")}
        disabled={disabled} value={reasoningEffort}
        onChange={(e) => setReasoningEffort(e.target.value as CodexReasoningEffortWire)}>
        {REASONING_OPTIONS.map((effort) => (
          <option key={effort} value={effort}>{t(`codexNative.controls.reasoning.${effort}`)}</option>
        ))}
      </select>
    </div>
  );
}
