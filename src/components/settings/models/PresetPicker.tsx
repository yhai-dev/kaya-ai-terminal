// 供应商分层 Task 12(2026-10-16)—— 「+ 添加供应商」的目录选择器
// (PresetPicker):featured 排序(排序键小在前,蒸馏条目缺省排后)+ 搜索
// 全目录(id / name 子串,大小写不敏感);选中即由壳实例化 provider
// (preset_id 定格、端点预填、models 目录快照 source:"auto")。
// 数据源:Task 3 的 `providerCatalogList()`(Rust 编译期内嵌的
// models.dev 蒸馏 + overlay 合并视图;纯静态,零运行时外发)。

import { useEffect, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import {
  cachedProviderCatalog,
  loadProviderCatalog,
  type CatalogProvider,
} from "../../../lib/providerCatalog";

// 目录缓存已提升到 lib/providerCatalog.ts 共享(Phase 3 Task 4:
// ProviderDetail 也要查目录条目 —— 同一份快照、同一个在途 promise)。

/** 排序:featured(小在前)优先,其余按名称(大小写不敏感)字典序。 */
export function sortCatalog(list: CatalogProvider[]): CatalogProvider[] {
  return [...list].sort((a, b) => {
    const fa = a.featured ?? Number.MAX_SAFE_INTEGER;
    const fb = b.featured ?? Number.MAX_SAFE_INTEGER;
    if (fa !== fb) return fa - fb;
    return a.name.toLowerCase().localeCompare(b.name.toLowerCase());
  });
}

export function PresetPicker({
  onPick,
  onClose,
}: {
  /** 选中目录条目(壳据此实例化新 provider 草稿)。 */
  onPick: (entry: CatalogProvider) => void;
  onClose: () => void;
}) {
  const { t } = useTranslation("settings");
  const [catalog, setCatalog] = useState<CatalogProvider[]>(
    cachedProviderCatalog() ?? [],
  );
  const [query, setQuery] = useState("");

  useEffect(() => {
    let live = true;
    void loadProviderCatalog().then((list) => {
      if (live) setCatalog(list);
    });
    return () => {
      live = false;
    };
  }, []);

  // Escape 关闭(2026-10-17 review M7;挂 window 与 AboutDialog 同款,
  // IME 合成中的 Esc 不拦截)。
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      if (e.isComposing || e.keyCode === 229) return;
      e.preventDefault();
      e.stopPropagation();
      onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose]);

  const visible = useMemo(() => {
    const q = query.trim().toLowerCase();
    const filtered = q
      ? catalog.filter(
          (c) =>
            c.id.toLowerCase().includes(q) || c.name.toLowerCase().includes(q),
        )
      : catalog;
    return sortCatalog(filtered);
  }, [catalog, query]);

  return (
    <div
      className="preset-picker-overlay"
      data-navigation-overlay
      data-testid="settings-preset-picker"
      onClick={(e) => {
        // 点遮罩关闭(点面板内部不冒泡)
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div className="preset-picker">
        <div className="preset-picker-header">
          <h3 className="settings-detail-title">{t("llm.presetPickerTitle")}</h3>
          <button
            className="ghost-btn"
            data-testid="settings-preset-close"
            onClick={onClose}
          >
            ✕
          </button>
        </div>
        <input
          type="text"
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          placeholder={t("llm.presetSearchPlaceholder")}
          data-testid="settings-preset-search"
          autoFocus
        />
        <div className="preset-picker-list">
          {visible.map((c) => (
            <div
              key={c.id}
              className="settings-item-row settings-item-row--clickable"
              role="button"
              tabIndex={0}
              data-testid={`settings-preset-item-${c.id}`}
              onClick={() => onPick(c)}
              onKeyDown={(e) => {
                if (e.key === "Enter" || e.key === " ") {
                  e.preventDefault();
                  onPick(c);
                }
              }}
            >
              <span className="settings-item-row-main">
                <span className="settings-item-row-name">{c.name}</span>
                <span className="model-profile-item-bindings">
                  {t("llm.modelCount", { count: c.models.length })}
                </span>
              </span>
            </div>
          ))}
          {visible.length === 0 && (
            <div className="hint hint--sub" data-testid="settings-preset-empty">
              {t("llm.presetEmpty")}
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
