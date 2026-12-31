import { useEffect, useRef, type ReactNode } from "react";
import { useStore } from "../lib/store";
import { i18next } from "../lib/i18n";
import { mapSystemLocale } from "../lib/locale";
import { detectSystemLocale } from "../lib/tauri";

/**
 * 顶层 Locale Provider。职责:
 *
 * 1. **Boot detection**:store.locule 为 undefined 时调 Rust `detect_system_locale`,
 *    用 `mapSystemLocale` 映射到 `"zh-CN" | "en"`,写入 store。
 *    中文产品 → zh 用户首次启动看到中文;海外用户首次启动看到英文。
 *
 * 2. **store ↔ i18next sync**:store.locule 变化时调 `i18next.changeLanguage`,
 *    所有 `t("key")` 消费者自动 re-render 出对应语言。
 *
 * 3. **Idempotency**:boot detection effect 用 ref + cancelled flag 防止
 *    React StrictMode 双调用或异步竞态。已检测过的不再检测(节流)。
 *
 * **不在本组件 init i18next** —— init 移到 `main.tsx::bootstrap()` 在
 * React mount 之前 await 完成,否则首次 render 时 useTranslation() 还没
 * 拿到 i18next 实例,t() 抛 NO_I18NEXT_INSTANCE,React tree 在
 * `<TerminalBooting>` 处崩(round-65 e2e regression 2026-07-05)。
 *
 * 不在 boot 时立即调 detect 的边界:server-side render 时 invoke 不存在,
 * 用 try/catch + typeof window === "undefined" 兜底。
 */
export function LocaleProvider({ children }: { children: ReactNode }) {
  const locale = useStore((s) => s.locale);
  const detectedRef = useRef(false);

  // Boot detection — 只在 store.locule 为 undefined 且未检测过时跑一次
  useEffect(() => {
    if (detectedRef.current) return;
    if (locale !== undefined) {
      // 用户已有偏好,无需检测
      detectedRef.current = true;
      return;
    }
    if (typeof window === "undefined") return; // SSR safety

    let cancelled = false;
    detectedRef.current = true;
    (async () => {
      try {
        const sysLocale = await detectSystemLocale();
        if (cancelled) return;
        const mapped = mapSystemLocale(sysLocale);
        useStore.setState({ locale: mapped });
      } catch (err) {
        if (cancelled) return;
        // 不要 toast —— 这是 boot-time,用户还没看到 UI;console.warn 即可
        console.warn("[i18n] detectSystemLocale failed, defaulting to zh-CN:", err);
        useStore.setState({ locale: "zh-CN" });
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [locale]);

  // Sync store.locule → i18next.changeLanguage
  useEffect(() => {
    // i18next 未初始化时跳过 —— main.tsx::bootstrap 负责在 React mount 前
    // 完成 init;但单元测试 + 任何绕过 main.tsx 的 mount 路径(SSR 等)
    // 可能没初始化,直接调 changeLanguage 会 throw(undefined.language)。
    if (!i18next.isInitialized) return;
    if (locale && i18next.language !== locale) {
      i18next.changeLanguage(locale).catch((err) => {
        console.warn(`[i18n] changeLanguage(${locale}) failed:`, err);
      });
    }
  }, [locale]);

  return <>{children}</>;
}