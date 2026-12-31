// 新建 / 编辑 / 保存项目弹窗（2026-11-30 项目维度侧栏归组）。
// 原生 <dialog> + showModal() + Escape 关闭 + IME 守卫；
// Git URL 走 Rust git_project_normalize_url 单一归一化源，本地目录走 validate_dir +
// git_project_resolve 检查，若目录已有 Git remote 则阻止误存为目录项目并提供一键切换。

import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { useStore, type WorkspaceProjectKind } from "../lib/store";
import {
  gitProjectNormalizeUrl,
  gitProjectResolve,
  validateDir,
  type NormalizedGitRepo,
} from "../lib/tauri";
import { dirBasename } from "../lib/projectGroups";

export interface ProjectEditInitial {
  projectId?: string;
  autoGroupKey?: string;
  kind: WorkspaceProjectKind;
  name: string;
  repoKey?: string;
  repoUrl?: string;
  directoryPath?: string;
  knownDirs?: string[];
}

export function ProjectEditDialog({
  mode,
  initial,
  onClose,
}: {
  mode: "create" | "edit" | "promote";
  initial?: ProjectEditInitial;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const dialogRef = useRef<HTMLDialogElement | null>(null);
  const requestSeq = useRef(0);

  const [kind, setKind] = useState<WorkspaceProjectKind>(initial?.kind ?? "git");
  const [name, setName] = useState(initial?.name ?? "");
  const [nameEdited, setNameEdited] = useState(Boolean(initial?.name));
  const [repoUrl, setRepoUrl] = useState(initial?.repoUrl ?? "");
  const [normalizedRepo, setNormalizedRepo] = useState<NormalizedGitRepo | null>(
    initial?.kind === "git" && initial.repoKey
      ? {
          repo_key: initial.repoKey,
          repo_name: initial.name || initial.repoKey.split("/").pop() || "",
          display_url: initial.repoUrl || `https://${initial.repoKey}`,
        }
      : null,
  );
  const [directoryPath, setDirectoryPath] = useState(initial?.directoryPath ?? "");
  const [switchToGit, setSwitchToGit] = useState<NormalizedGitRepo | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const busyRef = useRef(busy);
  busyRef.current = busy;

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
      if (event.isComposing || event.keyCode === 229) return;
      if (event.key !== "Escape") return;
      event.preventDefault();
      if (!busyRef.current) closeRef.current();
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, []);

  const previewRepoUrl = async (raw: string): Promise<NormalizedGitRepo | null> => {
    const trimmed = raw.trim();
    if (!trimmed) {
      setNormalizedRepo(null);
      return null;
    }
    const seq = ++requestSeq.current;
    try {
      const normalized = await gitProjectNormalizeUrl(trimmed);
      if (seq !== requestSeq.current) return null;
      setNormalizedRepo(normalized);
      if (!nameEdited && normalized.repo_name) {
        setName(normalized.repo_name);
      }
      return normalized;
    } catch {
      if (seq === requestSeq.current) setNormalizedRepo(null);
      return null;
    }
  };

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (busyRef.current) return;
    setError(null);
    setSwitchToGit(null);
    busyRef.current = true;
    setBusy(true);
    try {
      const st = useStore.getState();
      if (kind === "git") {
        const trimmedUrl = repoUrl.trim();
        if (!trimmedUrl) {
          setNormalizedRepo(null);
          setError(t("agentsSidebar.projects.dialog.errorInvalidRepoUrl"));
          return;
        }
        let norm: NormalizedGitRepo | null = null;
        try {
          norm = await gitProjectNormalizeUrl(trimmedUrl);
        } catch {
          norm = null;
        }
        if (!norm) {
          setNormalizedRepo(null);
          setError(t("agentsSidebar.projects.dialog.errorInvalidRepoUrl"));
          return;
        }
        setNormalizedRepo(norm);
        const effectiveName = name.trim() || norm.repo_name;
        if (!effectiveName) {
          setError(t("agentsSidebar.projects.dialog.errorEmptyName"));
          return;
        }
        if (mode === "edit" && initial?.projectId) {
          const res = st.updateWorkspaceProject(initial.projectId, {
            name: effectiveName,
            kind: "git",
            repoKey: norm.repo_key,
            repoUrl: norm.display_url,
          });
          if (!res.ok) {
            setError(
              t(
                res.error === "duplicate"
                  ? "agentsSidebar.projects.dialog.errorDuplicate"
                  : res.error === "empty_name"
                    ? "agentsSidebar.projects.dialog.errorEmptyName"
                    : "agentsSidebar.projects.dialog.errorUnknown",
              ),
            );
            return;
          }
          close();
          return;
        }
        const inheritedCollapsed =
          mode === "promote" && initial?.autoGroupKey
            ? Boolean(st.autoProjectCollapsed[initial.autoGroupKey])
            : false;
        const inheritedKnownDirs =
          initial?.kind === "git" && initial.repoKey === norm.repo_key
            ? initial.knownDirs
            : undefined;
        const res = st.addWorkspaceProject({
          name: effectiveName,
          kind: "git",
          repoKey: norm.repo_key,
          repoUrl: norm.display_url,
          knownDirs: inheritedKnownDirs,
          collapsed: inheritedCollapsed,
        });
        if (!res.ok) {
          setError(
            t(
              res.error === "duplicate"
                ? "agentsSidebar.projects.dialog.errorDuplicate"
                : res.error === "empty_name"
                  ? "agentsSidebar.projects.dialog.errorEmptyName"
                  : "agentsSidebar.projects.dialog.errorUnknown",
            ),
          );
          return;
        }
        close();
        return;
      }

      // kind === "directory"
      const trimmedDir = directoryPath.trim();
      if (!trimmedDir) {
        setError(t("agentsSidebar.projects.dialog.errorInvalidDir"));
        return;
      }
      const checked = await validateDir(trimmedDir).catch(() => null);
      if (!checked?.exists || !checked.is_dir) {
        setError(t("agentsSidebar.projects.dialog.errorInvalidDir"));
        return;
      }
      const resolvedMap = await gitProjectResolve([trimmedDir], { force: true }).catch(() => null);
      const identity = resolvedMap?.[trimmedDir];
      if (!identity || identity.kind === "unavailable") {
        setError(t("agentsSidebar.projects.dialog.errorVerifyFailed"));
        return;
      }
      if (identity.kind === "git_repo") {
        // 阻止将带 remote 的 Git 仓库误存为目录项目，提供一键切换为 Git 项目。
        setSwitchToGit({
          repo_key: identity.repo_key,
          repo_name: identity.repo_name,
          display_url: identity.display_url,
        });
        return;
      }
      // local_git 与 projectGroups 归组口径保持一致使用后端规范化后的 top_level；
      // 普通目录使用 canonical_dir；两者均由 Rust canonicalize_existing_dir 严格产出，不回落原始输入。
      const effectiveDir =
        identity.kind === "local_git" ? identity.top_level : identity.canonical_dir;
      if (!effectiveDir) {
        setError(t("agentsSidebar.projects.dialog.errorVerifyFailed"));
        return;
      }
      const effectiveName = name.trim() || dirBasename(effectiveDir);
      if (!effectiveName) {
        setError(t("agentsSidebar.projects.dialog.errorEmptyName"));
        return;
      }

      if (mode === "edit" && initial?.projectId) {
        const res = st.updateWorkspaceProject(initial.projectId, {
          name: effectiveName,
          kind: "directory",
          directoryPath: effectiveDir,
        });
        if (!res.ok) {
          setError(
            t(
              res.error === "duplicate"
                ? "agentsSidebar.projects.dialog.errorDuplicate"
                : res.error === "empty_name"
                  ? "agentsSidebar.projects.dialog.errorEmptyName"
                  : "agentsSidebar.projects.dialog.errorUnknown",
            ),
          );
          return;
        }
        close();
        return;
      }
      const inheritedCollapsed =
        mode === "promote" && initial?.autoGroupKey
          ? Boolean(st.autoProjectCollapsed[initial.autoGroupKey])
          : false;
      const res = st.addWorkspaceProject({
        name: effectiveName,
        kind: "directory",
        directoryPath: effectiveDir,
        collapsed: inheritedCollapsed,
      });
      if (!res.ok) {
        setError(
          t(
            res.error === "duplicate"
              ? "agentsSidebar.projects.dialog.errorDuplicate"
              : res.error === "empty_name"
                ? "agentsSidebar.projects.dialog.errorEmptyName"
                : "agentsSidebar.projects.dialog.errorUnknown",
          ),
        );
        return;
      }
      close();
    } finally {
      busyRef.current = false;
      setBusy(false);
    }
  };

  const titleKey =
    mode === "edit"
      ? "agentsSidebar.projects.dialog.editTitle"
      : mode === "promote"
        ? "agentsSidebar.projects.dialog.saveTitle"
        : "agentsSidebar.projects.dialog.createTitle";

  return (
    <dialog
      ref={dialogRef}
      className="agents-runtime-dialog project-edit-dialog"
      aria-labelledby="project-edit-dialog-title"
      data-testid="project-edit-dialog"
      onCancel={(e) => {
        e.preventDefault();
        if (!busyRef.current) closeRef.current();
      }}
    >
      <div className="agents-runtime-head">
        <h2 id="project-edit-dialog-title" className="agents-runtime-title">
          {t(titleKey)}
        </h2>
      </div>
      <form className="agents-runtime-form" onSubmit={(e) => void handleSubmit(e)}>
        <div className="agents-runtime-field">
          <label id="project-edit-kind-label">{t("agentsSidebar.projects.dialog.kindLabel")}</label>
          <div
            className="project-dialog-segment"
            role="group"
            aria-labelledby="project-edit-kind-label"
          >
            <button
              type="button"
              aria-pressed={kind === "git"}
              data-testid="project-edit-kind-git"
              disabled={busy}
              onClick={() => {
                setKind("git");
                setError(null);
                setSwitchToGit(null);
              }}
            >
              {t("agentsSidebar.projects.dialog.kindGit")}
            </button>
            <button
              type="button"
              aria-pressed={kind === "directory"}
              data-testid="project-edit-kind-directory"
              disabled={busy}
              onClick={() => {
                setKind("directory");
                setError(null);
                setSwitchToGit(null);
              }}
            >
              {t("agentsSidebar.projects.dialog.kindDirectory")}
            </button>
          </div>
        </div>

        <div className="agents-runtime-field">
          <label htmlFor="project-edit-name-input">
            {t("agentsSidebar.projects.dialog.nameLabel")}
          </label>
          <input
            id="project-edit-name-input"
            type="text"
            maxLength={64}
            value={name}
            disabled={busy}
            placeholder={t("agentsSidebar.projects.dialog.namePlaceholder")}
            data-testid="project-edit-name"
            onChange={(e) => {
              setName(e.target.value);
              setNameEdited(true);
              setError(null);
            }}
          />
        </div>

        {kind === "git" ? (
          <div className="agents-runtime-field">
            <label htmlFor="project-edit-repo-url-input">
              {t("agentsSidebar.projects.dialog.repoUrlLabel")}
            </label>
            <input
              id="project-edit-repo-url-input"
              type="text"
              value={repoUrl}
              disabled={busy}
              placeholder={t("agentsSidebar.projects.dialog.repoUrlPlaceholder")}
              data-testid="project-edit-repo-url"
              onChange={(e) => {
                requestSeq.current += 1;
                setRepoUrl(e.target.value);
                setNormalizedRepo(null);
                setError(null);
              }}
              onBlur={() => {
                void previewRepoUrl(repoUrl);
              }}
            />
            {normalizedRepo && (
              <p className="agents-runtime-hint" data-testid="project-edit-repo-preview">
                {t("agentsSidebar.projects.dialog.repoKeyPreview", {
                  key: normalizedRepo.repo_key,
                })}
              </p>
            )}
          </div>
        ) : (
          <div className="agents-runtime-field">
            <label htmlFor="project-edit-dir-path-input">
              {t("agentsSidebar.projects.dialog.dirPathLabel")}
            </label>
            <input
              id="project-edit-dir-path-input"
              type="text"
              value={directoryPath}
              disabled={busy}
              placeholder={t("agentsSidebar.projects.dialog.dirPathPlaceholder")}
              data-testid="project-edit-dir-path"
              onChange={(e) => {
                const v = e.target.value;
                setDirectoryPath(v);
                setError(null);
                setSwitchToGit(null);
                if (!nameEdited && v.trim()) {
                  setName(dirBasename(v));
                }
              }}
            />
          </div>
        )}

        {switchToGit && (
          <div className="project-dialog-switch-hint" data-testid="project-edit-switch-git">
            <span>
              {t("agentsSidebar.projects.dialog.switchToGitHint", {
                key: switchToGit.repo_key,
              })}
            </span>
            <button
              type="button"
              data-testid="project-edit-switch-git-btn"
              onClick={() => {
                setKind("git");
                setRepoUrl(switchToGit.display_url);
                setNormalizedRepo(switchToGit);
                if (!nameEdited || !name.trim()) {
                  setName(switchToGit.repo_name);
                }
                setSwitchToGit(null);
                setError(null);
              }}
            >
              {t("agentsSidebar.projects.dialog.switchToGitAction")}
            </button>
          </div>
        )}

        {error && (
          <p className="agents-runtime-invalid" role="alert" data-testid="project-edit-error">
            {error}
          </p>
        )}

        <div className="agents-runtime-actions">
          <button
            type="button"
            className="agents-runtime-cancel"
            data-testid="project-edit-cancel"
            disabled={busy}
            onClick={close}
          >
            {t("agentsSidebar.projects.dialog.cancel")}
          </button>
          <button
            type="submit"
            className="agents-runtime-save"
            disabled={busy}
            data-testid="project-edit-save"
          >
            {t("agentsSidebar.projects.dialog.save")}
          </button>
        </div>
      </form>
    </dialog>
  );
}
