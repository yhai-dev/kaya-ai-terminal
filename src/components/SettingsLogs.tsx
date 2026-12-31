import { useState } from "react";
import { useTranslation } from "react-i18next";
import { rotateAppLog, getHomeDir } from "../lib/tauri";
import { SettingsDebug } from "./SettingsDebug";

/**
 * 「日志与调试」合并 tab(2026-10-12 设置页重设计 Task 1):
 * App 日志内容为主体;调试 section 仅 DEV 构建渲染(prod 退化为纯
 * App 日志)。原 SettingsAppLog 的 JSX 与逻辑整体搬到这里,
 * SettingsAppLog.tsx 已删除;round-126 的原始设计说明保留如下。
 *
 * Round-126 (2026-07-18): App diagnostic log settings panel.
 *
 * Production `.dmg` users have no way to view dev-only
 * `console.log` output from the WebView. To diagnose the next
 * cursor-not-visible bug recurrence, snapshotCursor (in
 * Terminal.tsx) writes to `~/.kaya/logs/app-YYYY-MM-DD.jsonl` via
 * the `appendAppLog` Tauri command. This panel gives the user two
 * actions:
 *
 *   1. **Open log folder** — invoke the Tauri `opener` plugin on
 *      `file://$HOME/.kaya/logs/` to reveal today's file in
 *      Finder. HOME comes from the `get_home_dir` Tauri command
 *      (same source as Rust `app_log_dir()`).
 *   2. **Prune logs older than 7 days** — invoke
 *      `app_log_rotate({ keep_days: 7 })` to delete expired files
 *      and free disk. Returns the count of files removed.
 *
 * Both actions are deliberately manual — the user controls when
 * cleanup happens rather than getting auto-rotated out from under
 * them mid-investigation. (Auto-rotation on every append would
 * delete a file the user is about to grep; bad UX.)
 *
 * This component does NOT itself write to the log — that's owned
 * by `snapshotCursor` in Terminal.tsx and any future diagnostic
 * sites. The panel is pure read/cleanup surface.
 */
export function SettingsLogs() {
  const { t } = useTranslation("settings");
  const [lastRotation, setLastRotation] = useState<{
    removed: number;
    when: number;
  } | null>(null);
  const [error, setError] = useState<string | null>(null);

  const handleOpenFolder = async () => {
    setError(null);
    try {
      // round-126 review C-1 (2026-07-20): HOME is resolved via the
      // existing `get_home_dir` Tauri command (Rust-side home dir,
      // the same source `app_log_dir()` uses). The previous
      // `process.env.HOME` probe was ALWAYS false in Tauri's
      // WebView — there are no Node globals in a WKWebView page and
      // vite.config.ts defines no `process` shim — so every user
      // fell through to the literal path `/Users/$USER/.kaya/logs/`,
      // and NSWorkspace does not shell-expand `$USER` in file://
      // URLs → the button failed 100% of the time in production
      // .dmg builds, for exactly the users this panel was built
      // for. (vitest runs on Node where `process.env.HOME` exists,
      // which is why a naive unit test looks green — the regression
      // lock in SettingsLogs.test.tsx mocks `get_home_dir`
      // instead of relying on the test-runner environment.)
      const home = await getHomeDir();
      const { openUrl } = await import("@tauri-apps/plugin-opener");
      await openUrl(`file://${home}/.kaya/logs/`);
    } catch (e) {
      setError(String(e));
    }
  };

  const handleRotate = async () => {
    setError(null);
    try {
      const removed = await rotateAppLog(7);
      setLastRotation({ removed, when: Date.now() });
    } catch (e) {
      setError(String(e));
    }
  };

  return (
    <>
      <div className="app-log-panel">
        <h3>{t("appLog.title")}</h3>
        <p className="hint">{t("appLog.summary")}</p>
        <details>
          <summary>{t("appLog.body1")}</summary>
          <p>{t("appLog.body2")}</p>
        </details>

        <div className="app-log-actions">
          <button
            type="button"
            className="ghost-btn"
            onClick={handleOpenFolder}
            data-testid="settings-app-log-open-folder"
          >
            {t("appLog.openFolder")}
          </button>
          <button
            type="button"
            className="ghost-btn"
            onClick={handleRotate}
            data-testid="settings-app-log-rotate"
          >
            {t("appLog.rotateNow")}
          </button>
        </div>

        {lastRotation && (
          <p className="app-log-status" data-testid="settings-app-log-status">
            {t("appLog.pruned", { count: lastRotation.removed })}
          </p>
        )}
        {error && (
          <p className="app-log-error" data-testid="settings-app-log-error">
            {error}
          </p>
        )}
      </div>

      {import.meta.env.DEV && (
        <>
          <h3>{t("tab.debug")}</h3>
          <SettingsDebug />
        </>
      )}
    </>
  );
}
