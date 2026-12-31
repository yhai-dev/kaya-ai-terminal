import { useEffect, useRef, useSyncExternalStore } from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import { getDraftLeave, resolveDraftLeave, subscribeDraftLeave } from "../lib/navigationDrafts";
import kayaLogo from "../assets/kaya-logo.png";
import "./ConfirmDialog.css";

export function UnsavedChangesDialog() {
  const state = useSyncExternalStore(subscribeDraftLeave, getDraftLeave);
  const { t } = useTranslation("settings");
  const dialog = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!state) return;
    const previous = document.activeElement as HTMLElement | null;
    const buttons = () => Array.from(dialog.current?.querySelectorAll<HTMLButtonElement>("button") ?? []);
    buttons()[0]?.focus();
    const onKey = (event: KeyboardEvent) => {
      if (event.isComposing || event.keyCode === 229) return;
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopImmediatePropagation();
        resolveDraftLeave("continue");
      } else if (event.key === "Tab") {
        const list = buttons();
        const index = list.indexOf(document.activeElement as HTMLButtonElement);
        if (index < 0 || (!event.shiftKey && index === list.length - 1) || (event.shiftKey && index === 0)) {
          event.preventDefault();
          (event.shiftKey ? list.at(-1) : list[0])?.focus();
        }
      }
    };
    window.addEventListener("keydown", onKey, true);
    return () => {
      window.removeEventListener("keydown", onKey, true);
      if (previous?.isConnected && !previous.closest("[inert]")) previous.focus();
    };
  }, [state?.id]);

  if (!state) return null;
  return createPortal(
    <div className="confirm-dialog-overlay" onMouseDown={(event) => {
      if (event.target === event.currentTarget) resolveDraftLeave("continue");
    }}>
      <div ref={dialog} className="confirm-dialog confirm-dialog--app-center"
        role="alertdialog" aria-modal="true" aria-labelledby="draft-leave-title" aria-describedby="draft-leave-message">
        <img className="confirm-dialog-icon" src={kayaLogo} alt="" draggable={false} />
        <div id="draft-leave-title" className="confirm-dialog-title">{t("unsaved.title")}</div>
        <div id="draft-leave-message" className="confirm-dialog-message">{t("unsaved.message", { scope: state.label })}</div>
        <div className="confirm-dialog-actions" style={{ flexWrap: "wrap" }}>
          <button className="confirm-dialog-btn confirm-dialog-btn--cancel" onClick={() => resolveDraftLeave("continue")}>{t("unsaved.continue")}</button>
          <button className="confirm-dialog-btn confirm-dialog-btn--cancel" onClick={() => resolveDraftLeave("discard")}>{t("unsaved.discard")}</button>
          {state.canSave && <button className="confirm-dialog-btn confirm-dialog-btn--ok" onClick={() => resolveDraftLeave("save")}>{t("unsaved.save")}</button>}
        </div>
      </div>
    </div>, document.body,
  );
}
