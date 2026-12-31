// Spec A: 解析 cwd 路径的工具。
//
// 浏览器/Vite 跑的时候 process.env 是 undefined,默认 ~/.kaya
// 没法直接展开成 /Users/example/.kaya(会变成 "/.kaya",导致
// safety check 把所有 /tmp /etc 命令都判成越界)。
//
// 解法:app 启动时从 Rust 拿一次 HOME,缓存到 module scope,后面所有 expand
// 都走这个 helper。
//
// 2026-06-17 之前曾用 process.env.HOME 兜底,但 Tauri WebView 里 process
// 不存在,process.env 恒为 undefined,那个兜底在生产环境永远拿不到值,
// 留下一个 boot 期间空 home 的 race window(2026-06-17 修复)。删除。
// vitest 单元测试如果需要 home,在 test 里 `vi.stubGlobal("process", ...)`
// 或者直接 mock `getHomeDir`,见 `__tests__/cwdUtil.test.ts`。

import { getHomeDir } from "./tauri";

let cachedHome: string | null = null;
let homePromise: Promise<string> | null = null;

export async function resolveHome(): Promise<string> {
  if (cachedHome !== null) return cachedHome;
  if (homePromise) return homePromise;
  homePromise = getHomeDir()
    .then((h) => {
      // 只缓存非空值 —— 空字符串说明 Rust 拿不到 HOME,下次重试
      if (h) cachedHome = h;
      homePromise = null;
      return h;
    })
    .catch(() => {
      // 拿不到 home:返回空字符串,boot 期间 expandTilde 会留原样让
      // 后面重试。**不要**在这里兜底 process.env(2026-06-17 修复
      // 后已删除,见文件头注释)。
      homePromise = null;
      return "";
    });
  return homePromise;
}

/** ~ / ~/... 展开为绝对路径。home 未解析时返回原样(boot 期间会重试) */
export function expandTilde(p: string, home: string): string {
  if (!home) return p; // 还没拿到 home,留原样让后面用 resolveHome 重做
  if (p === "~") return home;
  if (p.startsWith("~/")) return home + p.slice(1);
  return p;
}

/** cwd 是 ~ 形式 → 展开成绝对(用 cached home) */
export async function expandCwd(cwd: string): Promise<string> {
  if (!cwd.startsWith("~")) return cwd;
  const home = await resolveHome();
  return expandTilde(cwd, home);
}

/** 绝对路径的 home 前缀折叠成 ~(展示侧;expandTilde 的逆操作)。
 *  home 未解析(空串)时原样返回;边界必须是目录分隔符(/
 *  或 Windows \),防 /Users/example2 被 /Users/example 误折叠。 */
export function collapseHome(cwd: string, home: string): string {
  if (!home) return cwd;
  if (cwd === home) return "~";
  if (cwd.startsWith(home + "/") || cwd.startsWith(home + "\\")) {
    return "~" + cwd.slice(home.length);
  }
  return cwd;
}

/** cwd 展示拆成 { dir, base }:侧栏 cwd 行基名加粗用(2026-09-17)。
 *  容忍结尾分隔符;单段 / 根路径 dir 为空。v2.3.3 review R1:
 *  全分隔符输入(如 "//")剥尾后为空 —— 整个输入当基名展示,不渲染
 *  空基名。 */
export function cwdDisplayParts(cwd: string): { dir: string; base: string } {
  const trimmed = cwd.replace(/[/\\]+$/, "");
  if (!trimmed) return { dir: "", base: cwd };
  const idx = Math.max(trimmed.lastIndexOf("/"), trimmed.lastIndexOf("\\"));
  if (idx < 0) return { dir: "", base: trimmed };
  if (idx === 0) return { dir: "", base: trimmed };
  return { dir: trimmed.slice(0, idx + 1), base: trimmed.slice(idx + 1) };
}

/**
 * 在 shell 双引号字符串里安全地包一个路径。转义反斜杠、双引号、$、反引号、!。
 * 用户可能把 cwd 设为含空格 / 引号的目录(比如 ~/My "Weird" Path),
 * 跟 App.tsx / reconnect.ts 的 `cd "${expanded}"\n` 拼起来会:
 *   - 没转义:路径里的 `"` 提前关掉引号,后面的内容被 zsh 当成命令拼
 *   - 没转义:路径里的 `$(...)` / 反引号会被 zsh 当成命令替换
 *   - 没转义:zsh 的 `!` 在交互双引号里是 history expansion,会触发错误
 * 用法:`cd "${escapeForDoubleQuotedShell(expandCwd(root))}"\n`
 */
export function escapeForDoubleQuotedShell(p: string): string {
  return p
    .replace(/\\/g, "\\\\")
    .replace(/"/g, '\\"')
    .replace(/\$/g, "\\$")
    .replace(/`/g, "\\`")
    .replace(/!/g, "\\!");
}
