// Round-90c: custom confirmation modal that replaces plugin-dialog's NSAlert.
//
// Why custom (vs `ask()` from @tauri-apps/plugin-dialog):
//   1. Icon: NSAlert inherits the system "no app icon" folder/blank icon
//      when no parent window is supplied. We want kaya's logo.
//   2. Position: NSAlert always centers on the app window. We need the
//      tab-close dialog to center on the SHELL PANE (right side of the
//      split layout), not the whole app.
//   3. Cancel behavior: full control — `resolveConfirm(false)` is the
//      only path that sets the Promise to false; no native dialog
//      translation layer that could swallow Cancel as OK.
//
// The component is mounted ONCE at the App root. It subscribes to the
// confirmDialog singleton store and renders itself when there's a
// pending dialog. Uses createPortal to document.body so it's not
// clipped by overflow:hidden on the split panes.
//
// Positioning:
//   - position: "app-center" → fixed top:50% left:50% (centered on the
//     app window). Used for red-X app close.
//   - position: "shell-pane-center" → computed at open time from the
//     `.pane-terminal` element's getBoundingClientRect. Re-measured on
//     window resize while the dialog is open (so dragging the splitter
//     while the dialog is open keeps it centered on the new pane size).

import { useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import {
  getCurrentConfirm,
  subscribeConfirm,
  resolveConfirm,
  type ConfirmState,
} from "../lib/confirmDialog";
import kayaLogo from "../assets/kaya-logo.png";
import "./ConfirmDialog.css";

export function ConfirmDialog() {
  const { t } = useTranslation("common");
  const [opts, setOpts] = useState<ConfirmState | null>(getCurrentConfirm());
  const okButtonRef = useRef<HTMLButtonElement | null>(null);
  const cancelButtonRef = useRef<HTMLButtonElement | null>(null);
  // Re-measure on window resize so the dialog stays centered on the
  // shell pane while the user drags the splitter. position is recomputed
  // lazily inside the render based on opts.position + measured rect.
  const [shellRect, setShellRect] = useState<{
    left: number;
    top: number;
  } | null>(null);

  useEffect(() => {
    return subscribeConfirm(() => setOpts(getCurrentConfirm()));
  }, []);

  // Recompute shell-pane bounding rect whenever the dialog opens or
  // the window resizes. We use a single ResizeObserver on the pane
  // (the splitter drag changes its width) AND a window resize listener
  // (catches full-app resize).
  useEffect(() => {
    if (!opts || opts.position !== "shell-pane-center") {
      setShellRect(null);
      return;
    }
    const measure = () => {
      const shell = document.querySelector(
        ".pane-terminal",
      ) as HTMLElement | null;
      if (!shell) {
        setShellRect(null);
        return;
      }
      const r = shell.getBoundingClientRect();
      setShellRect({ left: r.left + r.width / 2, top: r.top + r.height / 2 });
    };
    measure();
    const shell = document.querySelector(".pane-terminal");
    const ro = shell ? new ResizeObserver(measure) : null;
    if (ro && shell) ro.observe(shell);
    window.addEventListener("resize", measure);
    return () => {
      if (ro) ro.disconnect();
      window.removeEventListener("resize", measure);
    };
  }, [opts]);

  // Escape key → Cancel. Must attach at window so the dialog doesn't
  // require focus (it auto-focuses the OK button on open, so the user
  // can also just press Esc from there). Skip when IME composition is
  // in flight (keyCode 229 / isComposing) so we don't swallow the IME's
  // own Esc-to-cancel-composition behavior — matches the same guard
  // pattern used in src/lib/imeState.ts.
  useEffect(() => {
    if (!opts) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      if (e.isComposing || e.keyCode === 229) return;
      e.preventDefault();
      e.stopPropagation();
      resolveConfirm(false);
    };
    window.addEventListener("keydown", onKey, true); // capture phase
    return () => window.removeEventListener("keydown", onKey, true);
  }, [opts]);

  // Auto-focus the OK button on open + restore focus on close (basic
  // focus management; the user can tab to Cancel from there).
  useEffect(() => {
    if (!opts) return;
    const previouslyFocused = document.activeElement as HTMLElement | null;
    okButtonRef.current?.focus();
    return () => {
      // Restore focus on close. If the previously focused element is
      // still in the DOM, focus it; otherwise let the browser pick.
      if (previouslyFocused && document.contains(previouslyFocused)) {
        previouslyFocused.focus();
      }
    };
  }, [opts]);

  // Focus trap: while the dialog is open, cycle Tab between OK and
  // Cancel so keyboard users can't tab out into the obscured app below
  // (where the backdrop blocks clicks but Tab would still leak focus
  // to other elements). Capture phase so we intercept before any
  // bubble-phase handler on the focused button processes the Tab.
  useEffect(() => {
    if (!opts) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Tab") return;
      if (e.isComposing || e.keyCode === 229) return;
      const active = document.activeElement;
      // Shift+Tab from OK → wrap to Cancel; Tab from Cancel → wrap to OK.
      if (e.shiftKey && active === okButtonRef.current) {
        e.preventDefault();
        cancelButtonRef.current?.focus();
      } else if (!e.shiftKey && active === cancelButtonRef.current) {
        e.preventDefault();
        okButtonRef.current?.focus();
      }
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [opts]);

  if (!opts) return null;

  // Compute the modal box's CSS positioning. For app-center, the
  // CSS uses transform: translate(-50%, -50%) so we just set top/left
  // to 50%. For shell-pane-center, we set top/left to the measured
  // shell pane center.
  const style: React.CSSProperties =
    opts.position === "shell-pane-center" && shellRect
      ? { left: `${shellRect.left}px`, top: `${shellRect.top}px` }
      : {};

  return createPortal(
    <div
      className="confirm-dialog-overlay"
      onMouseDown={(e) => {
        // Backdrop click → Cancel. Only fire when the click started
        // on the overlay itself (not on the dialog box).
        if (e.target === e.currentTarget) resolveConfirm(false);
      }}
      data-testid="confirm-dialog-overlay"
    >
      <div
        className={
          "confirm-dialog" +
          (opts.position === "shell-pane-center"
            ? " confirm-dialog--shell-pane"
            : " confirm-dialog--app-center")
        }
        style={style}
        role="alertdialog"
        aria-modal="true"
        aria-labelledby="confirm-dialog-title"
        aria-describedby="confirm-dialog-message"
        data-testid="confirm-dialog"
        data-confirm-id={opts.id}
      >
        <img
          className="confirm-dialog-icon"
          src={kayaLogo}
          alt="kaya"
          draggable={false}
        />
        {/* Always render the title div so aria-labelledby resolves even
          * if the caller passes an empty title. Empty title renders as
          * an invisible placeholder (accessibility tooling still
          * anchors the aria reference; visible space is collapsed). */}
        <div
          id="confirm-dialog-title"
          className="confirm-dialog-title"
          data-empty={opts.title ? undefined : "true"}
        >
          {opts.title ?? ""}
        </div>
        <div id="confirm-dialog-message" className="confirm-dialog-message">
          {opts.message}
        </div>
        <div className="confirm-dialog-actions">
          <button
            ref={cancelButtonRef}
            type="button"
            className="confirm-dialog-btn confirm-dialog-btn--cancel"
            onClick={() => resolveConfirm(false)}
            data-testid="confirm-dialog-cancel"
          >
            {t("cancel")}
          </button>
          <button
            ref={okButtonRef}
            type="button"
            className="confirm-dialog-btn confirm-dialog-btn--ok"
            onClick={() => resolveConfirm(true)}
            data-testid="confirm-dialog-ok"
          >
            {t("ok")}
          </button>
        </div>
      </div>
    </div>,
    document.body,
  );
}
