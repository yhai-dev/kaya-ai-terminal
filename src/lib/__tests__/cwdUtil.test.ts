import { describe, it, expect, beforeEach, vi } from "vitest";
import * as tauri from "../tauri";

vi.mock("../tauri", () => ({
  getHomeDir: vi.fn(),
}));

// NOTE: resolveHome caches results in module scope. Tests that need a fresh
// cache use vi.resetModules() + dynamic re-import so each runs against its
// own module instance.
// 2026-10-01 起还有第二个理由必须走 fresh import:agentIdentity.ts(d5c7b89c)
// 把 cwdUtil 拉进了全局 setup 的模块图(setup.ts → llmEventListener → … →
// agentIdentity → cwdUtil),cwdUtil 在 setup 阶段就以**真实** tauri 绑定
// 求值完毕,本文件顶部的 vi.mock("../tauri") 对静态 import 的 expandCwd
// 不再生效(getHomeDir 走 setup 的 IPC stub,返回 undefined)。凡断言依赖
// getHomeDir mock 的用例一律 resetModules + 动态 import。

import { collapseHome, cwdDisplayParts, expandTilde, expandCwd, escapeForDoubleQuotedShell } from "../cwdUtil";

describe("expandTilde", () => {
  it("returns path as-is when home is empty", () => {
    expect(expandTilde("~/foo", "")).toBe("~/foo");
  });

  it("expands ~ alone to home", () => {
    expect(expandTilde("~", "/Users/example")).toBe("/Users/example");
  });

  it("expands ~/foo to home/foo", () => {
    expect(expandTilde("~/foo/bar", "/Users/example")).toBe("/Users/example/foo/bar");
  });

  it("returns absolute paths unchanged", () => {
    expect(expandTilde("/tmp/x", "/Users/example")).toBe("/tmp/x");
  });

  it("returns relative paths unchanged (no ~ prefix)", () => {
    expect(expandTilde("foo/bar", "/Users/example")).toBe("foo/bar");
  });
});

describe("expandCwd", () => {
  beforeEach(() => {
    vi.mocked(tauri.getHomeDir).mockReset();
  });

  it("returns absolute cwd unchanged without calling getHomeDir", async () => {
    const spy = vi.mocked(tauri.getHomeDir);
    spy.mockClear();
    const result = await expandCwd("/tmp/foo");
    expect(result).toBe("/tmp/foo");
    expect(spy).not.toHaveBeenCalled();
  });

  it("expands ~/foo using resolved home", async () => {
    // fresh module:静态 import 的 expandCwd 在 setup 阶段已绑定真实
    // tauri(见文件头 NOTE),getHomeDir mock 够不到它。
    vi.resetModules();
    vi.mocked(tauri.getHomeDir).mockReset();
    vi.mocked(tauri.getHomeDir).mockResolvedValue("/Users/example");
    const { expandCwd: freshExpandCwd } = await import("../cwdUtil");
    const result = await freshExpandCwd("~/Developer");
    expect(result).toBe("/Users/example/Developer");
  });

  it("returns ~ unchanged if home is empty (fresh module)", async () => {
    // Reset modules so cachedHome / homePromise start fresh
    vi.resetModules();
    vi.mocked(tauri.getHomeDir).mockReset();
    vi.mocked(tauri.getHomeDir).mockResolvedValue("");
    const { expandCwd: freshExpandCwd } = await import("../cwdUtil");
    const result = await freshExpandCwd("~/foo");
    // expandTilde returns the original when home is empty
    expect(result).toBe("~/foo");
  });
});

describe("resolveHome", () => {
  beforeEach(() => {
    vi.mocked(tauri.getHomeDir).mockReset();
    // Reset module cache so each test sees a fresh cachedHome / homePromise
    vi.resetModules();
  });

  it("returns HOME from getHomeDir (Tauri primary path)", async () => {
    vi.mocked(tauri.getHomeDir).mockResolvedValue("/Users/example");
    const { resolveHome: fresh } = await import("../cwdUtil");
    const result = await fresh();
    expect(result).toBe("/Users/example");
  });

  it("returns empty string if getHomeDir throws (no process.env fallback)", async () => {
    // 2026-06-17: process.env.HOME fallback was removed. Tauri WebView
    // always exposes getHomeDir (via the Rust `get_home_dir` command);
    // if it throws, the boot-window "home empty" path is acceptable
    // (see cwdUtil.ts::resolveHome doc comment).
    vi.mocked(tauri.getHomeDir).mockRejectedValue(new Error("no tauri"));
    const { resolveHome: fresh } = await import("../cwdUtil");
    const result = await fresh();
    expect(result).toBe("");
  });

  it("dedupes concurrent calls via homePromise (single Tauri IPC)", async () => {
    // 第二个调用必须在第一个还没解析时就复用 in-flight promise,
    // 而不是又触发一次 getHomeDir。锁住 homePromise dedupe 路径。
    let calls = 0;
    vi.mocked(tauri.getHomeDir).mockImplementation(async () => {
      calls++;
      // 微小延迟让第二个 resolveHome 能在第一个解析前注册
      await new Promise((r) => setTimeout(r, 10));
      return "/Users/example";
    });
    const { resolveHome: fresh } = await import("../cwdUtil");

    const [a, b] = await Promise.all([fresh(), fresh()]);
    expect(a).toBe("/Users/example");
    expect(b).toBe("/Users/example");
    // dedupe:同一 in-flight promise 被复用,getHomeDir 只调一次
    expect(calls).toBe(1);
  });
});

// ─── escapeForDoubleQuotedShell ────────────────────────────────────────
// Spec A: 安全转义 cwd 路径防止 shell 双引号里的命令替换 / 历史扩展。
// App.tsx / reconnect.ts 用法:`cd "${escapeForDoubleQuotedShell(...)}"\n`
describe("escapeForDoubleQuotedShell", () => {
  it("escapes backslashes", () => {
    expect(escapeForDoubleQuotedShell("a\\b")).toBe("a\\\\b");
  });

  it("escapes double quotes", () => {
    expect(escapeForDoubleQuotedShell('a"b')).toBe('a\\"b');
  });

  it("escapes dollar signs (prevents $(...) command substitution)", () => {
    expect(escapeForDoubleQuotedShell("$foo")).toBe("\\$foo");
    expect(escapeForDoubleQuotedShell("$(rm -rf /)")).toBe("\\$(rm -rf /)");
  });

  it("escapes backticks (prevents `cmd` command substitution)", () => {
    expect(escapeForDoubleQuotedShell("`whoami`")).toBe("\\`whoami\\`");
  });

  it("escapes exclamation marks (prevents zsh history expansion in interactive double quotes)", () => {
    expect(escapeForDoubleQuotedShell("a!b")).toBe("a\\!b");
  });

  it("escapes all special chars together (real-world path)", () => {
    // 真实场景:用户 cwd 包含空格 + 引号 + $ + !
    expect(escapeForDoubleQuotedShell('My $HOME "test" `pwd` !wow\\path')).toBe(
      'My \\$HOME \\"test\\" \\`pwd\\` \\!wow\\\\path',
    );
  });

  it("returns plain ASCII path unchanged", () => {
    expect(escapeForDoubleQuotedShell("/Users/example/Developer")).toBe(
      "/Users/example/Developer",
    );
  });
});

// 2026-09-17 运行中 agent 可辨识性:侧栏卡片 cwd 行 / @ 菜单的展示口径。
describe("collapseHome", () => {
  it("collapses home prefix to ~", () => {
    expect(collapseHome("/Users/example/github/proj", "/Users/example")).toBe("~/github/proj");
  });

  it("collapses home itself to ~", () => {
    expect(collapseHome("/Users/example", "/Users/example")).toBe("~");
  });

  it("does not collapse prefix-similar sibling dirs", () => {
    expect(collapseHome("/Users/example2/proj", "/Users/example")).toBe("/Users/example2/proj");
  });

  it("returns cwd unchanged when home is empty", () => {
    expect(collapseHome("/Users/example/x", "")).toBe("/Users/example/x");
  });

  it("supports windows backslash boundary", () => {
    expect(collapseHome("C:\\Users\\example\\proj", "C:\\Users\\example")).toBe("~\\proj");
  });
});

describe("cwdDisplayParts", () => {
  it("splits dirname and basename for emphasis", () => {
    expect(cwdDisplayParts("~/github/kaya-repo")).toEqual({
      dir: "~/github/",
      base: "kaya-repo",
    });
  });

  it("tolerates trailing slash", () => {
    expect(cwdDisplayParts("~/github/proj/")).toEqual({ dir: "~/github/", base: "proj" });
  });

  it("root path keeps basename only", () => {
    expect(cwdDisplayParts("/")).toEqual({ dir: "", base: "/" });
  });

  it("single segment has no dir part", () => {
    expect(cwdDisplayParts("~")).toEqual({ dir: "", base: "~" });
  });

  it("all-separator input falls back to whole input as base (v2.3.3 review R1)", () => {
    // 全分隔符输入剥尾后为空 —— 整个输入当基名,不渲染空基名。
    expect(cwdDisplayParts("//")).toEqual({ dir: "", base: "//" });
    expect(cwdDisplayParts("\\\\")).toEqual({ dir: "", base: "\\\\" });
  });

  // v2.3.3 review R2(agent-23 #2):Windows 盘符根 —— 剥尾后是 "C:",
  // 无分隔符,整个当基名,不渲染空基名。R2 曾提议「末字符是分隔符」
  // 守卫,但剥尾正则已保证末字符不可能是分隔符(守卫是死代码)——
  // 用例锁定真实行为即可。
  it("Windows drive root renders whole drive as base, not empty", () => {
    expect(cwdDisplayParts("C:\\")).toEqual({ dir: "", base: "C:" });
    expect(cwdDisplayParts("C:/")).toEqual({ dir: "", base: "C:" });
    expect(cwdDisplayParts("D:\\work\\proj")).toEqual({ dir: "D:\\work\\", base: "proj" });
  });
});
