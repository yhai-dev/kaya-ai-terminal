// 设置页下钻重构(2026-10-13,阶段 1):详情页容器 ——
// 「← 返回」头 + 内容区 + 可选底部操作条。onBack 由使用方夹带丢弃闸等守卫。
import type { ReactNode } from "react";
import { useTranslation } from "react-i18next";

export function SettingsDetailPage({
  title,
  onBack,
  actions,
  children,
}: {
  title: ReactNode;
  onBack?: () => void;
  /** 底部操作条(删除 / 保存等);不传则不渲染容器 */
  actions?: ReactNode;
  children: ReactNode;
}) {
  const { t } = useTranslation("settings");
  return (
    <div className="settings-detail">
      <div className="settings-detail-header">
        {onBack && <button
          className="ghost-btn"
          data-testid="settings-detail-back"
          onClick={onBack}
        >
          ← {t("detail.back")}
        </button>}
        <h3 className="settings-detail-title">{title}</h3>
      </div>
      {children}
      {actions && (
        <div className="settings-detail-actions" data-testid="settings-detail-actions">
          {actions}
        </div>
      )}
    </div>
  );
}
