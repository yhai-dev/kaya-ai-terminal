import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useTranslation } from "react-i18next";
import { type ChatWorkspace, useStore } from "../lib/store";

function workspaceKey(project: ChatWorkspace) {
  return JSON.stringify([project.project_id, project.revision, project.grant_revision, project.directory_id, project.canonical_root]);
}

/** 桌面 Chat 不跟随活动终端。项目变更后保留明确失效的选项，等待用户重新选择。 */
export function ChatWorkspacePicker({ disabled }: { disabled: boolean }) {
  const { t } = useTranslation("chat");
  const selected = useStore((s) => s.chatWorkspace);
  const [projects, setProjects] = useState<ChatWorkspace[]>([]);
  const [failed, setFailed] = useState(false);
  const seq = useRef(0);
  const refresh = useCallback(() => {
    const ticket = ++seq.current;
    void invoke<ChatWorkspace[]>("codex_chat_projects").then((list) => {
      if (ticket !== seq.current) return;
      if (!Array.isArray(list)) throw new Error("workspace_unavailable");
      setProjects(list);
      setFailed(false);
    }).catch(() => {
      if (ticket !== seq.current) return;
      setProjects([]);
      setFailed(true);
    });
  }, []);
  useEffect(() => {
    refresh();
    window.addEventListener("focus", refresh);
    window.addEventListener("kaya:project-access-changed", refresh);
    return () => {
      ++seq.current;
      window.removeEventListener("focus", refresh);
      window.removeEventListener("kaya:project-access-changed", refresh);
    };
  }, [refresh]);
  if (!selected && projects.length === 0) {
    if (!failed) return null;
    const retry = t("composer.workspaceLoadFailed");
    return (
      <button type="button" className="ghost-btn chat-session-workspace"
        disabled={disabled} onClick={refresh} title={retry}>
        {retry}
      </button>
    );
  }
  const key = selected ? workspaceKey(selected) : "";
  const unavailable = selected && !projects.some((row) => workspaceKey(row) === key);
  return (
    <select
      className="chat-session-workspace"
      data-testid="chat-workspace"
      disabled={disabled}
      value={key}
      aria-label={t("composer.workspace")}
      title={selected?.canonical_root ?? t("composer.workspace")}
      onFocus={refresh}
      onChange={(event) => {
        const value = event.currentTarget.value;
        const next = projects.find((row) => workspaceKey(row) === value);
        if (value && !next) return;
        useStore.getState().setChatWorkspace(next ?? null);
      }}
    >
      <option value="">{t("composer.workspaceDefault")}</option>
      {unavailable && <option value={key} disabled>{t("composer.workspaceUnavailable")}</option>}
      {projects.map((row) => (
        <option key={workspaceKey(row)} value={workspaceKey(row)}>{row.canonical_root}</option>
      ))}
      {failed && <option value="info" disabled>
        {t("composer.workspaceLoadFailed")}
      </option>}
    </select>
  );
}
