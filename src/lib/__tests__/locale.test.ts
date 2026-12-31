import { describe, it, expect } from "vitest";
import {
  mapSystemLocale,
  SUPPORTED_LOCALES,
  DEFAULT_LOCALE,
  isSupportedLocale,
  type Locale,
} from "../locale";

describe("mapSystemLocale", () => {
  it("returns 'zh-CN' for empty / null / undefined input", () => {
    expect(mapSystemLocale("")).toBe("zh-CN");
    expect(mapSystemLocale(null)).toBe("zh-CN");
    expect(mapSystemLocale(undefined)).toBe("zh-CN");
  });

  it("returns 'zh-CN' for zh-* locales", () => {
    expect(mapSystemLocale("zh-CN")).toBe("zh-CN");
    expect(mapSystemLocale("zh-TW")).toBe("zh-CN");
    expect(mapSystemLocale("zh-HK")).toBe("zh-CN");
  });

  it("returns 'en' for non-zh locales", () => {
    expect(mapSystemLocale("en")).toBe("en");
    expect(mapSystemLocale("en-US")).toBe("en");
    expect(mapSystemLocale("en-GB")).toBe("en");
    expect(mapSystemLocale("ja-JP")).toBe("en");
    expect(mapSystemLocale("fr-FR")).toBe("en");
    expect(mapSystemLocale("es")).toBe("en");
  });

  it("handles casing and whitespace", () => {
    expect(mapSystemLocale("  zh-CN  ")).toBe("zh-CN");
    expect(mapSystemLocale("ZH-cn")).toBe("zh-CN");
  });

  it("returns canonical kebab-case for lowercase zh inputs", () => {
    // 锁定 invariant:mapSystemLocale 永远返回 canonical 形式 "zh-CN",
    // 不论用户传什么 case / 形式(防御性 — Rust + CLI 端都有同样 invariant,
    // 见 `crates/kaya-core/src/llm/locale.rs::from_system` 和
    // `crates/kaya-cli/src/i18n.rs::map_locale_str` 的 `map_locale_str_preserves_lowercase_zh` 测试)。
    expect(mapSystemLocale("zh-cn")).toBe("zh-CN");
    expect(mapSystemLocale("ZH")).toBe("zh-CN"); // uppercase alone
    expect(mapSystemLocale("zh")).toBe("zh-CN"); // no region
  });

  it("returns 'zh-CN' for whitespace-only input", () => {
    // 覆盖 line 27 (`if (trimmed.length === 0)` 守卫):
    // 空字符串 "" 走 line 25 (`!input`),但纯空白 "   " 不 falsy,
    // 必须 trim 后空 → 也回 "zh-CN"。
    expect(mapSystemLocale("   ")).toBe("zh-CN");
    expect(mapSystemLocale("\t\n")).toBe("zh-CN");
  });
});

describe("SUPPORTED_LOCALES", () => {
  it("contains zh-CN and en", () => {
    expect(SUPPORTED_LOCALES).toEqual(["zh-CN", "en"] as Locale[]);
  });

  it("is a Locale[] tuple (typed exhaustively)", () => {
    // Exhaustiveness guard: every member must satisfy isSupportedLocale
    for (const l of SUPPORTED_LOCALES) {
      expect(isSupportedLocale(l)).toBe(true);
    }
  });
});

describe("DEFAULT_LOCALE", () => {
  it("is zh-CN", () => {
    expect(DEFAULT_LOCALE).toBe("zh-CN");
  });
});

describe("isSupportedLocale", () => {
  it("returns true for canonical locales", () => {
    expect(isSupportedLocale("zh-CN")).toBe(true);
    expect(isSupportedLocale("en")).toBe(true);
  });

  it("returns false for unsupported / wrong-case / non-locale values", () => {
    expect(isSupportedLocale("en-US")).toBe(false);
    expect(isSupportedLocale("zh-cn")).toBe(false); // case-sensitive
    expect(isSupportedLocale("")).toBe(false);
    expect(isSupportedLocale(null)).toBe(false);
    expect(isSupportedLocale(undefined)).toBe(false);
    expect(isSupportedLocale(42)).toBe(false);
    expect(isSupportedLocale({})).toBe(false);
    expect(isSupportedLocale(["zh-CN"])).toBe(false);
  });
});