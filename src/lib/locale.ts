/**
 * Locale 类型 + 单一权威映射规则。
 *
 * 设计:zh-* → "zh-CN"(产品默认),其他 → "en"(海外用户 fallback 到英文),
 * 空 / null / undefined → "zh-CN"。这是 frontend 与 Rust 端共用的规则,
 * Rust 镜像实现见 `crates/kaya-core/src/llm/locale.rs::Locale::from_system`。
 */
export type Locale = "zh-CN" | "en";

export const SUPPORTED_LOCALES: Locale[] = ["zh-CN", "en"];

export const DEFAULT_LOCALE: Locale = "zh-CN";

/**
 * Map a BCP-47 / system-detected locale string to one of our supported locales.
 *
 * Rules:
 *   - empty / null / undefined → "zh-CN" (product default)
 *   - "zh-*"                    → "zh-CN"
 *   - everything else            → "en"
 *
 * Whitespace trimmed, case-insensitive prefix match.
 */
export function mapSystemLocale(input: string | null | undefined): Locale {
  if (!input) return DEFAULT_LOCALE;
  const trimmed = input.trim();
  if (trimmed.length === 0) return DEFAULT_LOCALE;
  const lower = trimmed.toLowerCase();
  if (lower.startsWith("zh")) return "zh-CN";
  return "en";
}

/** Type guard for runtime-validated locale strings (e.g. from localStorage). */
export function isSupportedLocale(value: unknown): value is Locale {
  return value === "zh-CN" || value === "en";
}