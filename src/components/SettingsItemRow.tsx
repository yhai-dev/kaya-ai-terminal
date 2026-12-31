// 设置页下钻重构(2026-10-13,阶段 1):多条目 tab 共用的摘要行。
// 值沿用 .model-profile-item 的视觉(border/radius/padding 见 App.css)。
import type { ReactNode } from "react";

/** 行内嵌套交互元素的选择器(2026-10-16 发版 review round-3 M2):焦点在
 *  这些元素上时,行级 Enter/Space 处理器必须让位 —— 元素自己的键盘语义
 *  (按钮 Enter 触发 click 等)与行点击会同时 firing,一次按键两个动作。
 *  鼠标点击路径的对称 guard 在各调用方(嵌套按钮 onClick 里
 *  stopPropagation,如 SettingsModels 的用量重试按钮),这里补键盘半边。 */
const INTERACTIVE_TARGET_SELECTOR =
  'button, a[href], input, select, textarea, summary, [role="button"], [role="link"], [role="checkbox"], [role="switch"]';

export function SettingsItemRow({
  statusTone,
  statusTitle,
  statusTestId,
  title,
  subtitle,
  trailing,
  onClick,
  disabled,
  testId,
  selected,
}: {
  /** 状态点色;不传则不渲染状态点 */
  statusTone?: "ok" | "off" | "warn";
  statusTitle?: string;
  statusTestId?: string;
  title: ReactNode;
  /** 副行(用量/绑定标签等),调用方自带 testid */
  subtitle?: ReactNode;
  /** 右侧徽标 / chip 区 */
  trailing?: ReactNode;
  onClick?: () => void;
  disabled?: boolean;
  testId?: string;
  /** 双栏布局的选中态高亮(2026-10-16 供应商分层 Task 12,模型 tab) */
  selected?: boolean;
}) {
  const clickable = !!onClick && !disabled;
  return (
    <div
      className={`settings-item-row${clickable ? " settings-item-row--clickable" : ""}${disabled ? " settings-item-row--disabled" : ""}${selected ? " settings-item-row--selected" : ""}`}
      data-testid={testId}
      onClick={clickable ? onClick : undefined}
      role={clickable ? "button" : undefined}
      tabIndex={clickable ? 0 : undefined}
      onKeyDown={
        clickable
          ? (e) => {
              if (e.key !== "Enter" && e.key !== " ") return;
              // 焦点在行内嵌套交互元素(按钮/输入框等)上时让位:
              // closest 可能一路命中行容器自身(role="button"),与
              // currentTarget 比对排除;命中行内元素则该元素自己处理按键。
              const hit =
                e.target instanceof Element &&
                e.target.closest(INTERACTIVE_TARGET_SELECTOR);
              if (hit && hit !== e.currentTarget) return;
              e.preventDefault();
              onClick!();
            }
          : undefined
      }
    >
      {statusTone && (
        <span
          className={`status-dot status-dot--${statusTone}`}
          data-testid={statusTestId}
          title={statusTitle}
        />
      )}
      <span className="settings-item-row-main">
        <span className="settings-item-row-name">{title}</span>
        {subtitle}
      </span>
      {trailing}
      {clickable && <span className="settings-item-row-chevron">›</span>}
    </div>
  );
}
