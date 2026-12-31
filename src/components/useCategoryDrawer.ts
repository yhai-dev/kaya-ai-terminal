import { useEffect, useRef, useState } from "react";

/** 设置与工具共用的窄屏分类抽屉；只隔离正文，顶栏仍可导航。 */
export function useCategoryDrawer(page: string) {
  const [open, setOpen] = useState(false);
  const toggleRef = useRef<HTMLButtonElement>(null);
  const drawerRef = useRef<HTMLElement>(null);

  useEffect(() => { setOpen(false); }, [page]);
  useEffect(() => {
    if (!open) return;
    const panel = drawerRef.current;
    const toggle = toggleRef.current;
    panel?.focus();
    const onResize = () => {
      if (window.innerWidth > 600) setOpen(false);
    };
    const onKey = (event: KeyboardEvent) => {
      if (event.isComposing || event.keyCode === 229 || panel?.closest("[inert]")
        || document.querySelector(".confirm-dialog-overlay, .app-menu, .pending-drawer-overlay, dialog[open], .modal-mask")) return;
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopImmediatePropagation();
        setOpen(false);
      }
    };
    window.addEventListener("resize", onResize);
    window.addEventListener("keydown", onKey, true);
    return () => {
      window.removeEventListener("resize", onResize);
      window.removeEventListener("keydown", onKey, true);
      const active = document.activeElement;
      // 不覆盖顶栏/新页面焦点，变宽后也不聚焦已隐藏的分类按钮。
      if ((active === document.body || (active && panel?.contains(active)))
        && toggle?.isConnected && !toggle.closest("[inert]") && toggle.getClientRects().length) toggle.focus();
    };
  }, [open]);

  return { open, setOpen, toggleRef, drawerRef };
}
