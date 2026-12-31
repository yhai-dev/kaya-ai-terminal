/** 跨平台路径归一化键（用于目录匹配与唯一性去重，不用于 UI 展示）：
 *  - 反斜杠统一为 `/`
 *  - 剥除 Windows verbatim 前缀（`\\?\UNC\` → `//`、`\\?\C:\` → `C:/`）
 *  - Windows 盘符路径整体转小写；Windows UNC `//Server/Share` 将主机与共享名折叠为小写
 *  - 剥除末尾冗余 `/`（保留 `/` 与 Windows 盘符根 `c:/`） */
export function normalizeDirPath(raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed) return "";
  let slash = trimmed.replace(/\\/g, "/");
  if (/^\/\/\?\/unc\//i.test(slash)) {
    slash = `//${slash.slice(8)}`;
  } else if (/^\/\/\?\/[a-zA-Z]:(?:\/|$)/.test(slash)) {
    slash = slash.slice(4);
  }
  const isWindowsDrive = /^[a-zA-Z]:(?:\/|$)/.test(slash);
  if (isWindowsDrive) {
    slash = slash.toLowerCase();
  } else if (slash.startsWith("//") && !slash.startsWith("///")) {
    const parts = slash.slice(2).split("/");
    if (parts[0]) parts[0] = parts[0].toLowerCase();
    if (parts[1]) parts[1] = parts[1].toLowerCase();
    slash = `//${parts.join("/")}`;
  }
  while (slash.length > 1 && slash.endsWith("/")) {
    if (isWindowsDrive && slash.length === 3 && slash[1] === ":" && slash[2] === "/") {
      break;
    }
    slash = slash.slice(0, -1);
  }
  return slash;
}
