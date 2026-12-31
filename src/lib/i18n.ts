import i18next from "i18next";
import Fetch from "i18next-fetch-backend";
import { initReactI18next } from "react-i18next";
import { DEFAULT_LOCALE, type Locale } from "./locale";

export const NAMESPACES = [
  "common",
  "chat",
  "settings",
  "terminal",
  "errors",
] as const;

/**
 * Initialize the i18next instance with backend loading from /locales/{lang}/{ns}.json.
 *
 * 必须 `.use(initReactI18next)` —— 否则 React 侧 `useTranslation()` hook
 * 拿不到 i18next 实例,所有 t() 调用会抛 NO_I18NEXT_INSTANCE → 组件崩溃 →
 * 整个 React tree 不 mount(round-65 e2e regression 2026-07-05)。
 *
 * Fallback chain: any language → "zh-CN" (canonical)。
 */
export async function initI18n(initialLocale: Locale): Promise<void> {
  await i18next
    .use(Fetch)
    .use(initReactI18next)
    .init({
      lng: initialLocale,
      fallbackLng: DEFAULT_LOCALE,
      ns: [...NAMESPACES],
      defaultNS: "common",
      debug: import.meta.env.DEV,
      interpolation: { escapeValue: false }, // React already escapes
      returnEmptyString: false,
      backend: {
        loadPath: "/locales/{{lng}}/{{ns}}.json",
      },
    });
}

/** Re-export the singleton for use in components / tests. */
export { i18next };