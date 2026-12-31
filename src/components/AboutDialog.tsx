// 设置页和兼容弹窗共用构建信息；更新过程仍由唯一 UpdateDialog 持有。

import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { useStore } from "../lib/store";
import { getAppInfo, type AppInfo } from "../lib/appInfo";
import kayaLogo from "../assets/kaya-logo.png";

/** 版权年份:优先取构建时间年份,build_time = "unknown" 时退回当前年。 */
function copyrightYear(buildTime: string): number {
  const y = new Date(buildTime).getFullYear();
  return Number.isNaN(y) ? new Date().getFullYear() : y;
}

export function AboutDialog({
  open,
  onClose,
  presentation = "dialog",
}: {
  open: boolean;
  onClose: () => void;
  presentation?: "dialog" | "page";
}) {
  const { t } = useTranslation("settings");
  const appInfo = useStore((s) => s.appInfo);
  // Fallback: store 没拿到数据时(理论上不会 —— App.tsx boot 总是 fetch,
  // 极端情况是 fetch 抛错后 store 永远 null),主动拉一次。
  // 用 useEffect 守 mounted 状态,unmount 之后 setState 安全忽略。
  const [fallback, setFallback] = useState<AppInfo | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (!open) return;
    if (appInfo !== null) return;
    // 已有 fallback 数据时不重复拉(关再开 dialog 不重复 IPC)
    if (fallback !== null) return;
    let cancelled = false;
    getAppInfo()
      .then((info) => {
        if (!cancelled) setFallback(info);
      })
      .catch((e) => {
        if (!cancelled) setError(String(e));
      });
    return () => {
      cancelled = true;
    };
  }, [appInfo, open, fallback]);

  // Escape 关闭弹窗(与 Settings 同守卫:IME 合成中的 Esc 不拦截)。
  useEffect(() => {
    if (!open || presentation === "page") return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      if (e.isComposing || e.keyCode === 229) return;
      onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [open, onClose, presentation]);

  if (!open) return null;

  const info = appInfo ?? fallback;

  const content = (
        <div className={presentation === "page" ? "about-page" : "modal-body"}>
          {!info ? (
            error ? (
              <p className="hint" data-testid="about-load-error">
                {t("about.loadError", { error })}
              </p>
            ) : (
              <p className="hint">{t("about.loading")}</p>
            )
          ) : (
            <div className="about-hero" data-testid="about-dialog">
              <img
                className="about-icon"
                src={kayaLogo}
                alt={info.product_name}
                draggable={false}
              />
              <div className="about-name" data-testid="about-product-name">
                {info.product_name}
              </div>
              <div className="about-version" data-testid="about-version">
                {t("about.version", {
                  version: info.version,
                  commit: info.git_commit,
                })}
                {info.build_mode === "debug" ? t("about.debugSuffix") : ""}
              </div>
              <div className="about-copyright" data-testid="about-copyright">
                {t("about.copyright", { year: copyrightYear(info.build_time) })}
              </div>
            </div>
          )}
        </div>
  );
  if (presentation === "page") return content;
  return (
    <div className="modal-mask" onClick={onClose}>
      <div className="modal" onClick={(e) => e.stopPropagation()}>
        <div className="modal-header">
          <h2>{t("about.title")}</h2>
          <button className="icon-btn" onClick={onClose} data-testid="about-dialog-close">
            {t("close")}
          </button>
        </div>
        {content}
      </div>
    </div>
  );
}
