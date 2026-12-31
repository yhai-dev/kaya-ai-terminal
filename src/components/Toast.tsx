import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { dismissToast, subscribeToasts, Toast as ToastT } from "../lib/toast";
import "./Toast.css";

export function ToastContainer() {
  const { t } = useTranslation("common");
  const [toasts, setToasts] = useState<ToastT[]>([]);
  useEffect(() => subscribeToasts(setToasts), []);
  return (
    <div className="toast-container" role="status" aria-live="polite">
      {toasts.map((toastItem) => (
        <div key={toastItem.id} className={`toast toast-${toastItem.kind}`}>
          <span className="toast-text">{toastItem.text}</span>
          {toastItem.actions && toastItem.actions.length > 0 && (
            <span className="toast-actions">
              {toastItem.actions.map((action) => (
                <button
                  key={action.label}
                  className="toast-action"
                  onClick={() => {
                    // 动作抛错不阻断 toast 关闭(点完即走)。
                    try {
                      action.onClick();
                    } catch (e) {
                      console.error("[toast] action failed", e);
                    }
                    dismissToast(toastItem.id);
                  }}
                >
                  {action.label}
                </button>
              ))}
            </span>
          )}
          <button
            className="toast-dismiss"
            onClick={() => dismissToast(toastItem.id)}
            aria-label={t("toast.dismiss")}
          >
            ×
          </button>
        </div>
      ))}
    </div>
  );
}
