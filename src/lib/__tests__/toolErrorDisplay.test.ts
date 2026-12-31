// toolErrorDisplay 纯函数测试(2026-09-07,简单有效原则)。
//
// Rust policy/safety gate 的 deny reason 形如 `[policy:allowlist-miss] <human>`
// —— 7 个前缀是给 LLM 映射回规则用的(PRIVACY.md 契约),用户看到这串
// 英文无法行动。friendlyToolErrorKey 把前缀映射成 i18n key,banner 显示
// 人话,原文进 title tooltip(排查面不丢)。
import { describe, expect, it } from "vitest";
import { DENY_PREFIX_KEY, friendlyToolErrorKey } from "../toolErrorDisplay";
import { DENY_PREFIXES } from "../runShellPolicy";

describe("friendlyToolErrorKey", () => {
  it("7 个 deny 前缀全部映射到各自 i18n key", () => {
    const cases: Array<[string, string]> = [
      ["[safety:dangerous] matches dangerous pattern: rm -rf", "message.tool.denyDangerous"],
      ["[safety:repl] REPL / interactive command", "message.tool.denyRepl"],
      ["[safety:operation] system mutating operation", "message.tool.denyOperation"],
      ["[policy:blacklist] permanent blacklist: curl", "message.tool.denyBlacklist"],
      ["[policy:allowlist-miss] base command 'foo' not in tables", "message.tool.denyAllowlistMiss"],
      ["[policy:trusted-read-miss] path outside ~/.kaya/", "message.tool.denyTrustedReadMiss"],
      ["[policy:trusted-download-miss] unsafe download target", "message.tool.denyTrustedDownloadMiss"],
    ];
    for (const [error, key] of cases) {
      expect(friendlyToolErrorKey(error)).toBe(key);
    }
  });

  it("7 个 key 互不相同(前缀→key 一一对应,不错位)", () => {
    const keys = [
      "[safety:dangerous]",
      "[safety:repl]",
      "[safety:operation]",
      "[policy:blacklist]",
      "[policy:allowlist-miss]",
      "[policy:trusted-read-miss]",
      "[policy:trusted-download-miss]",
    ].map((p) => friendlyToolErrorKey(`${p} x`));
    expect(new Set(keys).size).toBe(7);
  });

  it("无前缀错误返回 null(原文上屏)", () => {
    expect(friendlyToolErrorKey("blocked by policy: rm -rf")).toBeNull();
    expect(friendlyToolErrorKey("shell disconnected")).toBeNull();
    expect(friendlyToolErrorKey("Command timed out after 8s")).toBeNull();
    expect(friendlyToolErrorKey("")).toBeNull();
  });

  it("前缀必须在字符串开头(误伤防护:正文提到前缀不映射)", () => {
    expect(
      friendlyToolErrorKey("error: see [policy:allowlist-miss] for details"),
    ).toBeNull();
  });

  // 2026-09-07(review round-1 F6):7 前缀表现有三份拷贝 —— Rust
  // DenySubcategory::prefix()(policy.rs)/ 本模块 DENY_PREFIX_KEY /
  // runShellPolicy.ts 的 DENY_PREFIXES(audit-judge 镜像,唯一可信 TS 源)。
  // 按 CLAUDE.md 同步惯例改 Rust 前缀时镜像会跟着改,但本模块若漏改,
  // banner 静默退化为英文原文且零测试失败。本锁让第三份拷贝与镜像
  // 逐字对齐,漂移即红(Rust↔镜像漂移由 Rust 侧
  // deny_categories_table_has_7_entries_with_unique_prefixes 管)。
  it("DENY_PREFIX_KEY 的 7 个 key 与 runShellPolicy 镜像逐字一致(跨表 tripwire)", () => {
    const canonical = Object.values(DENY_PREFIXES).sort();
    const mapped = Object.keys(DENY_PREFIX_KEY).sort();
    expect(mapped).toEqual(canonical);
  });
});
