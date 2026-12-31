// Settings → "快捷键" tab —— 快捷键一览(2026-08-09,由「帮助」tab 改造)。
//
// 文档链接已迁到系统 Help 菜单(产品文档 → yunhouai.com/docs),
// 这里只保留快捷键表。
//
// 快捷键表与 src/App.tsx 的 hotkey handler(capture 阶段 window keydown)
// **手动同步** —— 改任意一边记得检查另一边。
// keys 符号 locale 无关,说明走 i18n(settings.json::shortcuts.shortcut.*)。
//
// Windows 移植 Phase 3a(2026-08-24):按平台渲染 —— macOS 显示 ⌘ 系,
// Windows 显示 Ctrl+Shift 系(⌘⌥ 组合 → Ctrl+Alt)。modifier 映射的
// source of truth 是 src/lib/platform.ts,这里只是展示层。
// Windows 的「水平分屏」键位(2026-08-26):基础 chord 自带 Shift,
// ⌘D / ⌘⇧D 两个变体无法区分,Ctrl+Shift+D 恒为垂直分屏;水平分屏
// (上下堆叠)由 Ctrl+Shift+S(Stack)承担(见 App.tsx ⌘D 分支注释)。
//
// 复用 Settings 既有 .form-row / .hint 样式,不引入新 CSS。

import { useTranslation } from "react-i18next";
import { isMacPlatform } from "../lib/platform";

const MONO: React.CSSProperties = {
  fontFamily:
    'ui-monospace, SFMono-Regular, "SF Mono", Menlo, Consolas, monospace',
  fontSize: "0.92em",
};

/** 顺序 = 表格展示顺序。descKey 对应 settings.json::shortcuts.shortcut.* */
const SHORTCUTS_MAC: { keys: string; descKey: string }[] = [
  { keys: "⌘T", descKey: "shortcuts.shortcut.newTab" },
  { keys: "⌘W", descKey: "shortcuts.shortcut.closePaneOrTabOrApp" },
  { keys: "⌘D", descKey: "shortcuts.shortcut.splitVertical" },
  { keys: "⌘⇧D", descKey: "shortcuts.shortcut.splitHorizontal" },
  { keys: "⌘⌥←→↑↓", descKey: "shortcuts.shortcut.paneNavigate" },
  { keys: "⌘1 – ⌘9", descKey: "shortcuts.shortcut.switchTabN" },
  { keys: "⌘⇧[ / ⌘⇧]", descKey: "shortcuts.shortcut.prevNextTab" },
  { keys: "⌘⇧F", descKey: "shortcuts.shortcut.toggleFocus" },
  { keys: "⌘0", descKey: "shortcuts.shortcut.resetFontSize" },
  { keys: "⌘= / ⌘+", descKey: "shortcuts.shortcut.fontSizeUp" },
  { keys: "⌘−", descKey: "shortcuts.shortcut.fontSizeDown" },
  { keys: "Esc", descKey: "shortcuts.shortcut.closeModal" },
];

const SHORTCUTS_WINDOWS: { keys: string; descKey: string }[] = [
  { keys: "Ctrl+Shift+T", descKey: "shortcuts.shortcut.newTab" },
  { keys: "Ctrl+Shift+W", descKey: "shortcuts.shortcut.closePaneOrTabOrApp" },
  { keys: "Ctrl+Shift+D", descKey: "shortcuts.shortcut.splitVertical" },
  { keys: "Ctrl+Shift+S", descKey: "shortcuts.shortcut.splitHorizontal" },
  { keys: "Ctrl+Alt+←→↑↓", descKey: "shortcuts.shortcut.paneNavigate" },
  { keys: "Ctrl+Shift+1 – 9", descKey: "shortcuts.shortcut.switchTabN" },
  { keys: "Ctrl+Shift+[ / ]", descKey: "shortcuts.shortcut.prevNextTab" },
  { keys: "Ctrl+Shift+F", descKey: "shortcuts.shortcut.toggleFocus" },
  { keys: "Ctrl+Shift+0", descKey: "shortcuts.shortcut.resetFontSize" },
  { keys: "Ctrl+Shift+=", descKey: "shortcuts.shortcut.fontSizeUp" },
  { keys: "Ctrl+Shift+-", descKey: "shortcuts.shortcut.fontSizeDown" },
  { keys: "Esc", descKey: "shortcuts.shortcut.closeModal" },
];

export function SettingsShortcuts() {
  const { t } = useTranslation("settings");
  // 平台判定必须放在 render 内:模块顶层求值会在 import 时按宿主平台冻结,
  // 测试里 beforeEach 才 stub 平台就来不及了(CI ubuntu 上曾因此冻结成
  // Windows 表)。两张常量表本身保持模块级。
  const shortcuts = isMacPlatform() ? SHORTCUTS_MAC : SHORTCUTS_WINDOWS;
  return (
    <div data-testid="settings-shortcuts">
      <h3>{t("shortcuts.title")}</h3>
      <p className="hint">{t("shortcuts.hint")}</p>

      {shortcuts.map((s) => (
        <div className="form-row" key={s.keys} data-testid="settings-shortcut-row">
          <label style={MONO}>{s.keys}</label>
          <span>{t(s.descKey)}</span>
        </div>
      ))}
    </div>
  );
}
