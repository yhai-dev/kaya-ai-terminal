// 桌面 Chat 模型切换器：展示「内置模型」与「我的模型（模型库）」分组。
// 切换前由 Rust 核验当前网关路由，保留不兼容原因与兼容徽标。
import { useEffect, useLayoutEffect, useRef, useState, Fragment, type CSSProperties } from "react";
import { useTranslation } from "react-i18next";
import { useStore, type ModelProfile } from "../lib/store";
import { useAuth } from "../lib/auth";
import { showToast } from "../lib/toast";
import {
  profileDisplayName,
  switchActiveModel,
  switchBuiltinModel,
} from "../lib/modelProfiles";
import { profileProviderId } from "../lib/modelLibrary";
import {
  orderChatModels,
  pickerHidden,
  selectionDisplayName,
  useChatModels,
} from "../lib/chatModels";
import {
  fetchCodexModelCompatibility,
  formatCodexRuntimeError,
  lookupModelCompat,
  parseCodexRuntimeErrorCode,
  type CodexModelCompatEntry,
} from "../lib/codexRuntime";
import { ModelIcon, WorkspaceIcon } from "./icons";
import { useOptionalAppNavigation } from "./AppNavigation";

export function ModelSwitcher({
  onOpen,
  onOpenSettings,
  placement = "topbar",
}: {
  /** 打开菜单时回调(App.tsx 用来关闭 Settings/About/Update/Agents 互斥面板) */
  onOpen: () => void;
  /** 「管理模型…」回调(App.tsx 打开 Settings 通用页) */
  onOpenSettings: () => void;
  placement?: "topbar" | "composer";
}) {
  const { t } = useTranslation("common");
  const [open, setOpen] = useState(false);
  const toggleRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const [menuPosition, setMenuPosition] = useState<CSSProperties>();
  const navigation = useOptionalAppNavigation();
  const workspaceVisible = !navigation || navigation.location.kind === "workspace";
  const viewMode = useStore((s) => s.viewMode);
  const profiles = useStore((s) => s.modelProfiles);
  const activeModelId = useStore((s) => s.activeModelId);
  const builtinChatModel = useStore((s) => s.builtinChatModel);
  const removed = useStore((s) => s.removedChatModelId === s.activeModelId);
  const paidAccess = useAuth((s) => s.hasPaidAccess());
  const catalogStatus = useChatModels((s) => s.status);
  const catalogModels = useChatModels((s) => s.models);
  const [compatEntries, setCompatEntries] = useState<CodexModelCompatEntry[]>([]);
  const builtins = profiles.filter((p) => p.kind === "builtin");
  const byoks = profiles.filter((p) => p.kind === "byok");
  // 2026-10-16(供应商分层 Task 13):「我的模型」按 provider 分组 ——
  // 选项源是 providerModelToProfile 投影列表(id = `<provider_id>:<model_id>`
  // compound,name = provider 名,同一 provider 的模型连续相邻);组键 =
  // provider 段(profileProviderId,按第一个冒号切;旧式裸 id 原样成组),
  // 组标签 = provider 名。Map 按首现顺序保稳。
  // 不用 useMemo(2026-10-17 review M8):byoks 是每次 render 新建的
  // filter 结果,依赖永不命中,memo 只剩开销;分组本身足够便宜。
  const byokGroups = (() => {
    const groups = new Map<string, { id: string; label: string; items: ModelProfile[] }>();
    for (const p of byoks) {
      const gid = profileProviderId(p.id);
      const g = groups.get(gid);
      if (g) g.items.push(p);
      else groups.set(gid, { id: gid, label: p.name || p.model, items: [p] });
    }
    return [...groups.values()];
  })();
  const builtinProfile = builtins[0];
  const activeIsBuiltin =
    !removed && builtinProfile !== undefined && activeModelId === builtinProfile.id;
  const catalogOpen = !pickerHidden(catalogStatus, catalogModels);
  const orderedModels = orderChatModels(catalogModels);
  const defaultEntry = orderedModels.find((m) => m.default);

  const active = profiles.find((p) => p.id === activeModelId);
  const activeName = !active
    ? ""
    : active.kind === "builtin" && builtinChatModel
      ? (selectionDisplayName(catalogModels, builtinChatModel) ?? builtinChatModel)
      : profileDisplayName(active, t("modelSwitcher.builtin"));
  const unavailable = activeModelId !== "builtin" && !active;
  const label = removed
    ? t("modelSwitcher.removed")
    : unavailable
      ? t("modelSwitcher.unavailable")
      : activeName || t("modelSwitcher.builtin");
  const tooltip = placement === "composer"
    ? `${t("chat:composer.modelScope")}: ${label}`
    : t("modelSwitcher.tooltip", { name: label });

  // 打开菜单且具备有效试用/订阅时触发 TTL 守卫刷新（受 5min TTL / 退避双闸保护）。
  useEffect(() => {
    if (open && paidAccess) void useChatModels.getState().refresh();
  }, [open, paidAccess]);

  useEffect(() => {
    if (!open) return;
    let cancelled = false;
    void fetchCodexModelCompatibility()
      .then((entries) => {
        if (cancelled) return;
        setCompatEntries(Array.isArray(entries) ? entries : []);
      })
      .catch(() => {
        if (cancelled) return;
        setCompatEntries([]);
      });
    return () => {
      cancelled = true;
    };
  }, [open]);

  useEffect(() => {
    if (!workspaceVisible || (placement === "composer" && viewMode === "terminal-focused")) setOpen(false);
  }, [workspaceVisible, viewMode, placement]);

  useLayoutEffect(() => {
    if (!open) return;
    const position = () => {
      if (placement !== "composer") return;
      const rect = toggleRef.current?.getBoundingClientRect();
      if (!rect) return;
      const width = Math.min(320, window.innerWidth - 24);
      setMenuPosition({
        top: "auto", right: "auto", width,
        left: Math.max(12, Math.min(rect.left, window.innerWidth - width - 12)),
        bottom: Math.max(12, window.innerHeight - rect.top + 8),
        maxHeight: Math.max(80, rect.top - 68),
        overflowY: "auto",
      });
    };
    position();
    menuRef.current?.querySelector<HTMLElement>('[role="menuitem"]')?.focus();
    window.addEventListener("resize", position);
    return () => window.removeEventListener("resize", position);
  }, [open, placement]);

  useEffect(() => {
    if (!open) return;
    const dismissOutside = (event: PointerEvent | FocusEvent) => {
      const target = event.target as Node;
      if (toggleRef.current?.parentElement?.contains(target)) return;
      // 新菜单/弹窗已接管焦点，关闭时不恢复旧触发按钮。
      setOpen(false);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.isComposing || e.keyCode === 229) return;
      if (toggleRef.current?.closest("[inert], [hidden]")
        || [...document.querySelectorAll(".confirm-dialog-overlay, dialog[open], .app-main-menu, [data-navigation-overlay]")]
          .some((element) => !element.closest("[inert], [hidden]"))) return;
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopImmediatePropagation();
        setOpen(false);
        toggleRef.current?.focus();
      } else if (["ArrowDown", "ArrowUp", "Home", "End", "Tab"].includes(e.key)) {
        const items = Array.from(menuRef.current?.querySelectorAll<HTMLElement>('[role="menuitem"]') ?? []);
        if (!items.length) return;
        e.preventDefault();
        const index = items.indexOf(document.activeElement as HTMLElement);
        const next = e.key === "Home" ? 0 : e.key === "End" ? items.length - 1
          : (index + (e.key === "ArrowUp" || (e.key === "Tab" && e.shiftKey) ? -1 : 1) + items.length) % items.length;
        items[next]?.focus();
      }
    };
    document.addEventListener("pointerdown", dismissOutside, true);
    document.addEventListener("focusin", dismissOutside, true);
    window.addEventListener("keydown", onKey, true);
    return () => {
      document.removeEventListener("pointerdown", dismissOutside, true);
      document.removeEventListener("focusin", dismissOutside, true);
      window.removeEventListener("keydown", onKey, true);
    };
  }, [open]);

  const builtinCompat = lookupModelCompat(
    compatEntries,
    builtinProfile?.id ?? "builtin",
    true,
  );
  const builtinUnsupported =
    builtinCompat !== null && !builtinCompat.usable_in_codex;

  const byokCompat = (p: ModelProfile): CodexModelCompatEntry | null => {
    if (!p.id.includes(":")) {
      return compatEntries.length > 0
        ? {
            provider_id: "",
            model_id: p.model,
            is_builtin: false,
            status: "unsupported",
            reason_code: "provider_required",
            usable_in_codex: false,
          }
        : null;
    }
    return lookupModelCompat(compatEntries, p.id, false);
  };

  const compatReasonText = (compat: CodexModelCompatEntry): string => {
    const key = `modelSwitcher.compatReasons.${compat.reason_code}`;
    const translated = t(key);
    return translated !== key
      ? translated
      : t(`modelSwitcher.compat.${compat.status}`);
  };

  const renderCompatBadge = (compat: CodexModelCompatEntry | null) => {
    if (!compat) return null;
    const reason = compatReasonText(compat);
    return (
      <span
        className={`app-menu-item-meta model-menu-badge model-compat-badge--${compat.status}`}
        data-testid="model-compat-badge"
        data-compat-status={compat.status}
        title={reason}
      >
        {t(`modelSwitcher.compat.${compat.status}`)}
      </span>
    );
  };

  const showSwitchError = (error: unknown) => {
    showToast("warning", formatCodexRuntimeError(parseCodexRuntimeErrorCode(error) ?? "switch_failed", t));
  };

  const pickBuiltinModel = (targetId: string) => () => {
    if (builtinUnsupported && builtinCompat) {
      showToast("warning", compatReasonText(builtinCompat));
      return;
    }
    setOpen(false);
    toggleRef.current?.focus();
    const targetName = targetId
      ? (selectionDisplayName(catalogModels, targetId) ?? targetId)
      : t("modelSwitcher.builtin");
    void switchBuiltinModel(targetId).then((switched) => {
      if (switched) {
        showToast("info", t("modelSwitcher.switched", { name: targetName }));
      }
    }).catch(showSwitchError);
  };

  const pick = (p: ModelProfile) => () => {
    const compat = byokCompat(p);
    if ((compat?.usable_in_codex === false || (removed && !compat))) {
      showToast("warning", compat ? compatReasonText(compat) : t("chat:validation.modelRemoved"));
      return;
    }
    setOpen(false);
    toggleRef.current?.focus();
    void switchActiveModel(p.id).then((switched) => {
      if (switched) {
        showToast(
          "info",
          t("modelSwitcher.switched", {
            name: profileDisplayName(p, t("modelSwitcher.builtin")),
          }),
        );
      }
    }).catch(showSwitchError);
  };

  // byok 条目(Task 13 分组形态):供应商名在组头,条目主文本 = 模型 id。
  const renderByokItem = (p: ModelProfile) => {
    const compat = byokCompat(p);
    const unsupported = compat !== null && !compat.usable_in_codex;
    return (
      <button
        key={p.id}
        role="menuitem"
        className={unsupported ? "app-menu-item model-menu-item--unsupported" : "app-menu-item"}
        aria-disabled={unsupported ? "true" : undefined}
        title={compat ? compatReasonText(compat) : undefined}
        onClick={pick(p)}
        data-testid={`model-item-${p.id}`}
      >
        <span>{p.model}</span>
        {renderCompatBadge(compat)}
        {!removed && p.id === activeModelId && (
          <span className="app-menu-item-meta">✓</span>
        )}
      </button>
    );
  };

  return (
    <div className={`model-switcher model-switcher--${placement}`}>
      <button
        ref={toggleRef}
        className="ghost-btn model-switcher-btn"
        onClick={() => {
          const next = !open;
          setOpen(next);
          if (next) onOpen();
        }}
        title={tooltip}
        aria-label={tooltip}
        aria-haspopup="menu"
        aria-expanded={open}
        data-testid="model-switcher-btn"
      >
        {placement === "composer" ? <>
          <span className="model-switcher-label">{label}</span>
          <WorkspaceIcon name="chevron" size={14} />
        </> : <ModelIcon size={16} />}
      </button>
      {open && (
        <>
          <div
            className="app-menu-backdrop"
            onClick={() => { setOpen(false); toggleRef.current?.focus(); }}
            data-testid="model-switcher-backdrop"
          />
          <div
            ref={menuRef}
            className="app-menu model-menu--right"
            style={placement === "composer" ? menuPosition : undefined}
            role="menu"
            data-testid="model-switcher-menu"
            onMouseDown={(event) => event.preventDefault()}
          >
            {placement === "composer" && <div className="model-menu-scope">{t("chat:composer.modelScope")}</div>}
            {removed && <div className="model-menu-section" role="status">{t("chat:validation.modelRemoved")}</div>}
            <div className="model-menu-section">
              {t("modelSwitcher.builtinSection")}
            </div>
            {catalogOpen ? (
              <>
                <button
                  role="menuitem"
                  className={builtinUnsupported ? "app-menu-item model-menu-item--unsupported" : "app-menu-item"}
                  aria-disabled={builtinUnsupported ? "true" : undefined}
                  title={builtinCompat ? compatReasonText(builtinCompat) : undefined}
                  onClick={pickBuiltinModel("")}
                  data-testid="model-item-builtin-follow-default"
                >
                  <span>
                    {t("modelSwitcher.followDefault")}
                    {defaultEntry && (
                      <span className="model-menu-item-sub">
                        {t("modelSwitcher.followDefaultSub", {
                          name: defaultEntry.display_name,
                        })}
                      </span>
                    )}
                  </span>
                  {renderCompatBadge(builtinCompat)}
                  {activeIsBuiltin && builtinChatModel === "" && (
                    <span className="app-menu-item-meta">✓</span>
                  )}
                </button>
                {orderedModels.map((m) => {
                  const current = activeIsBuiltin && builtinChatModel === m.id;
                  return (
                    <button
                      key={m.id}
                      role="menuitem"
                      className={builtinUnsupported ? "app-menu-item model-menu-item--unsupported" : "app-menu-item"}
                      aria-disabled={builtinUnsupported ? "true" : undefined}
                      title={builtinCompat ? compatReasonText(builtinCompat) : undefined}
                      onClick={pickBuiltinModel(m.id)}
                      data-testid={`model-item-builtin-${m.id}`}
                    >
                      <span>{m.display_name}</span>
                      {m.default && (
                        <span className="app-menu-item-meta model-menu-badge">
                          {t("modelSwitcher.defaultBadge")}
                        </span>
                      )}
                      {renderCompatBadge(builtinCompat)}
                      {current && (
                        <span className="app-menu-item-meta">✓</span>
                      )}
                    </button>
                  );
                })}
              </>
            ) : (
              <>
                {builtinChatModel !== "" && (
                  <button
                    role="menuitem"
                    className={builtinUnsupported ? "app-menu-item model-menu-item--unsupported" : "app-menu-item"}
                    aria-disabled={builtinUnsupported ? "true" : undefined}
                    title={builtinCompat ? compatReasonText(builtinCompat) : undefined}
                    onClick={pickBuiltinModel("")}
                    data-testid="model-item-builtin-follow-default"
                  >
                    <span>{t("modelSwitcher.followDefault")}</span>
                    {renderCompatBadge(builtinCompat)}
                  </button>
                )}
                {builtins.map((p) => (
                  <button
                    key={p.id}
                    role="menuitem"
                    className={builtinUnsupported ? "app-menu-item model-menu-item--unsupported" : "app-menu-item"}
                    aria-disabled={builtinUnsupported ? "true" : undefined}
                    title={builtinCompat ? compatReasonText(builtinCompat) : undefined}
                    onClick={pickBuiltinModel(builtinChatModel)}
                    data-testid={`model-item-${p.id}`}
                  >
                    <span>{t("modelSwitcher.builtin")}</span>
                    {renderCompatBadge(builtinCompat)}
                    {activeIsBuiltin && (
                      <span className="app-menu-item-meta">✓</span>
                    )}
                  </button>
                ))}
              </>
            )}
            <div className="app-menu-divider" />
            <div className="model-menu-section">
              {t("modelSwitcher.myModels")}
            </div>
            {byoks.length === 0 && (
              <div className="model-menu-section model-menu-section--empty">
                {t("modelSwitcher.myModelsEmpty")}
              </div>
            )}
            {byokGroups.map((g) => (
              <Fragment key={g.id}>
                <div
                  className="model-menu-section model-menu-group"
                  data-testid={`model-group-${g.id}`}
                >
                  {g.label}
                </div>
                {g.items.map(renderByokItem)}
              </Fragment>
            ))}
            <div className="app-menu-divider" />
            <button
              role="menuitem"
              className="app-menu-item"
              onClick={() => {
                setOpen(false);
                onOpenSettings();
              }}
              data-testid="model-switcher-manage"
            >
              <span>{t("modelSwitcher.manage")}</span>
            </button>
          </div>
        </>
      )}
    </div>
  );
}
