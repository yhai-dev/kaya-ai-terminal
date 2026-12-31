// 项目能力接入对话框(阶段二,2026-11-02;spec §2)。
//
// 只有本地用户显式操作才能建立/刷新/撤回项目元数据授权;LLM 工具与 peer
// 永远不会经过这里。形态与 AgentRuntimeConfigDialog 一致:原生 <dialog> +
// showModal(),Escape 统一走本地 close。
//
// 授权范围:
// - 项目根:由后端按当前实例 cwd 复验,前端不传路径;
// - 标准用户配置根:对话框逐项展示,用户勾选后才授权;
// - 额外目录(extra roots):一行一个绝对路径,必须真实存在且位于项目外。
//
// 版本闸:项目 revision 与 grant revision 都随请求带上,旧对话框不能覆盖
// 更新的授权。
import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { agentRuntimeInstanceGet } from "../lib/tauri";
import {
  coordinationProjectAccessGet,
  coordinationProjectEnroll,
  coordinationProjectRefresh,
  coordinationProjectRevoke,
  type CoordinationProjectAccessView,
  type CoordinationProjectAccessGrant,
} from "../lib/coordination";

type LoadState =
  | { kind: "loading" }
  | { kind: "ready"; generation: string; view: CoordinationProjectAccessView }
  | { kind: "invalid" }
  | { kind: "error"; code: string };

const ERROR_TEXT: Record<string, string> = {
  coordination_unavailable: "projectAccess.error.coordinationUnavailable",
  unknown_instance: "projectAccess.error.unknownInstance",
  unknown_project: "projectAccess.error.unknownProject",
  project_revision_conflict: "projectAccess.error.revisionConflict",
  grant_revision_conflict: "projectAccess.error.revisionConflict",
  project_not_enrolled: "projectAccess.error.notEnrolled",
  invalid_source_event: "projectAccess.error.invalidRoots",
  root_symlink: "projectAccess.error.rootSymlink",
  root_not_directory: "projectAccess.error.rootNotDirectory",
  extra_root_redundant: "projectAccess.error.extraRedundant",
  capability_scan_failed: "projectAccess.error.scanFailed",
};

function errorKey(code: string): string {
  return ERROR_TEXT[code] ?? "projectAccess.error.generic";
}

function parseExtraRoots(text: string): string[] {
  return text
    .split("\n")
    .map((line) => line.trim())
    .filter((line) => line.length > 0);
}

function errorCode(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export function ProjectAccessDialog({
  paneId,
  agentId,
  instanceId,
  onClose,
}: {
  paneId: string;
  agentId: string;
  instanceId: string;
  onClose: () => void;
}) {
  const { t } = useTranslation("chat");
  const dialogRef = useRef<HTMLDialogElement | null>(null);
  const titleId = `project-access-title-${paneId}`;

  const [state, setState] = useState<LoadState>({ kind: "loading" });
  const [includeUserConfig, setIncludeUserConfig] = useState(false);
  const [extraRootsText, setExtraRootsText] = useState("");
  const [busy, setBusy] = useState(false);
  const [actionError, setActionError] = useState<string | null>(null);
  // 加载请求序号：旧请求晚到不得覆盖新实例 / 新一次打开的结果。
  const loadToken = useRef(0);

  const close = () => {
    const el = dialogRef.current;
    if (el) {
      if (typeof el.close === "function") el.close();
      else el.removeAttribute("open");
    }
    onClose();
  };
  const closeRef = useRef(close);
  closeRef.current = close;

  useEffect(() => {
    const el = dialogRef.current;
    if (!el) return;
    if (typeof el.showModal === "function") {
      if (!el.open) el.showModal();
    } else {
      el.setAttribute("open", "");
    }
  }, []);

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.preventDefault();
      closeRef.current();
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, []);

  const load = async () => {
    const token = ++loadToken.current;
    setState({ kind: "loading" });
    setActionError(null);
    try {
      const info = await agentRuntimeInstanceGet(paneId);
      if (token !== loadToken.current) return;
      if (info.agent_id !== agentId || !info.generation.trim()) {
        setState({ kind: "invalid" });
        return;
      }
      const view = await coordinationProjectAccessGet({
        tab_id: paneId,
        agent_id: agentId,
        generation: info.generation,
      });
      if (token !== loadToken.current) return;
      setIncludeUserConfig(view.grant?.include_user_config ?? false);
      setExtraRootsText(
        (view.grant?.extra_roots ?? []).map((root) => root.path).join("\n"),
      );
      setState({ kind: "ready", generation: info.generation, view });
    } catch (error) {
      if (token !== loadToken.current) return;
      setState({ kind: "error", code: errorCode(error) });
    }
  };

  useEffect(() => {
    void load();
    return () => {
      // 卸载 / 换实例后使在途请求失效。
      loadToken.current += 1;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [paneId, agentId]);

  const applyView = (view: CoordinationProjectAccessView) => {
    setIncludeUserConfig(view.grant?.include_user_config ?? false);
    setExtraRootsText((view.grant?.extra_roots ?? []).map((root) => root.path).join("\n"));
    setState((current) =>
      current.kind === "ready" ? { ...current, view } : current,
    );
  };

  const run = async (
    action: (
      generation: string,
      view: CoordinationProjectAccessView,
    ) => Promise<CoordinationProjectAccessView>,
  ) => {
    if (state.kind !== "ready") return;
    // 动作也走同一个序号：换实例 / 卸载后旧响应不得覆盖新对话框。
    const token = ++loadToken.current;
    setBusy(true);
    setActionError(null);
    try {
      const view = await action(state.generation, state.view);
      if (token !== loadToken.current) return;
      applyView(view);
    } catch (error) {
      if (token !== loadToken.current) return;
      setActionError(errorKey(errorCode(error)));
    } finally {
      if (token === loadToken.current) setBusy(false);
    }
  };

  const enroll = () =>
    run((generation, view) =>
      coordinationProjectEnroll({
        tab_id: paneId,
        agent_id: agentId,
        generation,
        expected_project_revision: view.project.revision,
        expected_grant_revision: view.grant?.revision ?? null,
        include_user_config: includeUserConfig,
        extra_roots: parseExtraRoots(extraRootsText),
      }),
    );

  const refresh = () =>
    run((_generation, view) =>
      coordinationProjectRefresh({
        project_id: view.project.project_id,
        agent_id: agentId,
        expected_project_revision: view.project.revision,
        expected_grant_revision: requireGrant(view).revision,
      }),
    );

  const revoke = () =>
    run((_generation, view) =>
      coordinationProjectRevoke({
        project_id: view.project.project_id,
        agent_id: agentId,
        expected_project_revision: view.project.revision,
        expected_grant_revision: requireGrant(view).revision,
      }),
    );

  return (
    <dialog
      ref={dialogRef}
      className="agents-runtime-dialog project-access-dialog"
      aria-labelledby={titleId}
      data-testid={`project-access-dialog-${paneId}`}
    >
      <div className="agents-runtime-head">
        <h2 id={titleId} className="agents-runtime-title">
          {t("projectAccess.title", { instance: instanceId })}
        </h2>
        <p className="agents-runtime-target">{agentId}</p>
      </div>

      <div className="agents-runtime-form">
        {state.kind === "loading" && (
          <p className="agents-runtime-hint" data-testid="project-access-loading">
            {t("projectAccess.loading")}
          </p>
        )}
        {state.kind === "invalid" && (
          <p className="agents-runtime-invalid" data-testid="project-access-invalid">
            {t("projectAccess.invalidInstance")}
          </p>
        )}
        {state.kind === "error" && (
          <p className="agents-runtime-invalid" data-testid="project-access-error">
            {t(errorKey(state.code))}
          </p>
        )}
        {state.kind === "ready" && (
          <ProjectAccessBody
            view={state.view}
            includeUserConfig={includeUserConfig}
            extraRootsText={extraRootsText}
            busy={busy}
            onIncludeUserConfig={setIncludeUserConfig}
            onExtraRootsText={setExtraRootsText}
          />
        )}
        {actionError && (
          <p className="agents-runtime-invalid" data-testid="project-access-action-error">
            {t(actionError)}
          </p>
        )}
      </div>

      <div className="agents-runtime-actions">
        {state.kind === "ready" && (
          <button
            type="button"
            className="agents-runtime-save"
            data-testid="project-access-enroll"
            disabled={busy}
            onClick={() => void enroll()}
          >
            {t(state.view.grant ? "projectAccess.update" : "projectAccess.enroll")}
          </button>
        )}
        {state.kind === "ready" && state.view.grant && (
          <>
            <button
              type="button"
              className="agents-runtime-cancel-pending"
              data-testid="project-access-refresh"
              disabled={busy}
              onClick={() => void refresh()}
            >
              {t("projectAccess.refresh")}
            </button>
            <button
              type="button"
              className="agents-runtime-cancel-pending"
              data-testid="project-access-revoke"
              disabled={busy}
              onClick={() => void revoke()}
            >
              {t("projectAccess.revoke")}
            </button>
          </>
        )}
        <button type="button" className="agents-runtime-cancel" onClick={close}>
          {t("projectAccess.close")}
        </button>
      </div>
    </dialog>
  );
}

function requireGrant(view: CoordinationProjectAccessView): CoordinationProjectAccessGrant {
  if (!view.grant) throw new Error("project_not_enrolled");
  return view.grant;
}

function ProjectAccessBody({
  view,
  includeUserConfig,
  extraRootsText,
  busy,
  onIncludeUserConfig,
  onExtraRootsText,
}: {
  view: CoordinationProjectAccessView;
  includeUserConfig: boolean;
  extraRootsText: string;
  busy: boolean;
  onIncludeUserConfig: (value: boolean) => void;
  onExtraRootsText: (value: string) => void;
}) {
  const { t } = useTranslation("chat");
  const snapshot = view.snapshot;
  const snapshotState = snapshot
    ? snapshot.state === "ready" && new Date(snapshot.stale_after) > new Date()
      ? "ready"
      : "stale"
    : "none";
  return (
    <>
      <div className="agents-runtime-current">
        <span className="agents-runtime-current-label">{t("projectAccess.project")}</span>
        <span className="agents-runtime-current-state" data-testid="project-access-root">
          {view.project.canonical_root}
        </span>
      </div>
      <p className="agents-runtime-hint">
        {t(`projectAccess.enrollment.${view.project.enrollment}`)}
      </p>

      <label className="agents-runtime-field">
        <span>{t("projectAccess.includeUserConfig")}</span>
        <input
          type="checkbox"
          data-testid="project-access-include-user"
          checked={includeUserConfig}
          disabled={busy}
          onChange={(event) => onIncludeUserConfig(event.target.checked)}
        />
      </label>
      <ul className="agents-runtime-hint" data-testid="project-access-user-roots">
        {view.standard_user_roots.map((root) => (
          <li key={root.root_id}>{root.path}</li>
        ))}
      </ul>
      {view.standard_user_roots.length === 0 && (
        <p className="agents-runtime-hint">{t("projectAccess.noUserRoots")}</p>
      )}

      <label className="agents-runtime-field">
        <span>{t("projectAccess.extraRoots")}</span>
        <textarea
          rows={3}
          data-testid="project-access-extra-roots"
          value={extraRootsText}
          disabled={busy}
          placeholder={t("projectAccess.extraRootsPlaceholder")}
          onChange={(event) => onExtraRootsText(event.target.value)}
        />
      </label>

      <div className="agents-runtime-current">
        <span className="agents-runtime-current-label">{t("projectAccess.snapshot")}</span>
        <span className="agents-runtime-current-state" data-testid="project-access-snapshot">
          {t(`projectAccess.snapshotState.${snapshotState}`)}
        </span>
      </div>
      {snapshot && (
        <>
          <p className="agents-runtime-hint">
            {t("projectAccess.definitionCount", { count: snapshot.definitions.length })}
          </p>
          <ul className="agents-runtime-hint" data-testid="project-access-definitions">
            {snapshot.definitions.slice(0, 20).map((definition) => (
              <li key={definition.definition_id}>
                {definition.kind} · {definition.name} · {definition.scope}
              </li>
            ))}
          </ul>
          {snapshot.diagnostics.length > 0 && (
            <ul className="agents-runtime-hint" data-testid="project-access-diagnostics">
              {snapshot.diagnostics.slice(0, 10).map((diagnostic, index) => (
                <li key={`${diagnostic.code}-${index}`}>{diagnostic.code}</li>
              ))}
            </ul>
          )}
        </>
      )}
      {!snapshot && (
        <p className="agents-runtime-hint" data-testid="project-access-not-scanned">
          {t("projectAccess.notScanned")}
        </p>
      )}
      <ProjectAccessDeclared view={view} />
    </>
  );
}

function ProjectAccessDeclared({ view }: { view: CoordinationProjectAccessView }) {
  const { t } = useTranslation("chat");
  const fields = view.snapshot?.declared.fields ?? {};
  const entries = Object.entries(fields);
  if (entries.length === 0) return null;
  return (
    <div data-testid="project-access-declared">
      <p className="agents-runtime-hint">{t("projectAccess.declared")}</p>
      <ul className="agents-runtime-hint">
        {entries.slice(0, 10).map(([field, fact]) => (
          <li key={field}>
            {field}: {fact.value}
          </li>
        ))}
      </ul>
    </div>
  );
}
