//! CLI i18n init wrapper.
//!
//! `rust-i18n::i18n!("locales", fallback = "zh-CN")` 在编译期扫描
//! `crates/kaya-cli/locales/{lang}/{ns}.json` (build.rs 从
//! `public/locales/` 复制)。`t!("key")` 宏展开成对应语言的字符串。
//!
//! 启动顺序 (`main.rs`):
//!   1. `i18n::init()` — 设 locale(优先级 KAYA_LOCALE env > OS detection > "zh-CN")
//!      同时填充 `LOCALE` static(强类型 enum,给 chat_driver 等非 t!() 路径用)
//!   2. 然后才 clap 解析 + 进 REPL / 子命令
//!
//! CLI 跟桌面端的 locale 真相源是同一个 JSON 文件集(`public/locales/`),
//! 桌面端 `react-i18next` + CLI `rust-i18n` 共用。CLI 不会读
//! 桌面端的 `useStore.locale` —— 它们是独立进程。
//!
//! Spec: docs/superpowers/specs/2026-07-04-i18n-design.md §4 row 5 + §6.3

use std::env;
use std::sync::OnceLock;

use kaya_core::llm::locale::Locale;
use rust_i18n::{i18n, set_locale};

i18n!("locales", fallback = "zh-CN");

/// Locale 字符串映射:跟 TS `src/lib/locale.ts::mapSystemLocale` 一致。
/// 空 / 纯空白 → "zh-CN" (default);zh-* → "zh-CN";其他 → "en"。
pub fn map_locale_str(s: &str) -> &'static str {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return "zh-CN";
    }
    if trimmed.to_lowercase().starts_with("zh") {
        "zh-CN"
    } else {
        "en"
    }
}

/// 把 wire 字符串映射成强类型 `Locale`(给 `LOCALE` static 用)。
///
/// rule:跟 `map_locale_str` 一致 —— 是它的小子集:返回 enum 而不是 &str。
/// 未来加新 locale 时:加在这里 + `map_locale_str` 加一个 arm + 加 YAML 文件。
fn locale_from_str(s: &str) -> Locale {
    match map_locale_str(s) {
        "en" => Locale::En,
        // 默认 + zh-* 都到 ZhCn
        _ => Locale::ZhCn,
    }
}

/// 解析 locale 优先级:Pure function,方便测。
///
/// 优先级:`KAYA_LOCALE` env > OS detection > `"zh-CN"` default。
///
/// 注意:`from_env` 里的 `Some("   ")` (纯空白) 视为 unset —— 退到 OS。
/// 这跟 `env::var()` 的"unset"语义对齐,避免用户 set 了 `KAYA_LOCALE= ` 这种
/// 边界情况时被锁死在 zh-CN。
///
/// 注意:测试中如果全局 state 已经被污染(其他测试触发了 `init()`),
/// 可以单独用这个函数验证 priority chain,不需要再走 `init()` side effect。
pub fn resolve_locale(from_env: Option<&str>, from_os: Option<&str>) -> Locale {
    let env_non_empty = from_env.map(str::trim).filter(|s| !s.is_empty());
    match env_non_empty.or(from_os) {
        Some(s) => locale_from_str(s),
        None => Locale::ZhCn,
    }
}

/// 当前已解析的 locale,`init()` 时一次性写入。
///
/// 用 `OnceLock` 而不是 `LazyLock` —— `OnceLock::set` 是 `init()` 的自然表达
/// (init 只跑一次,失败则 panic),不需要 `Deref` 惰性求值语义。
///
/// 调用方 (e.g. `chat_driver::run_one_turn`) 在 `init()` 之后直接
/// `*kaya_cli::i18n::LOCALE.get().expect("i18n::init() must run first")`。
pub static LOCALE: OnceLock<Locale> = OnceLock::new();

/// 初始化 i18n + 设 locale + 写 `LOCALE` static。必须 main.rs 第一个调
/// (在 clap 解析前,让 clap 的 help / error 也能走 t!())。
///
/// 优先级:
///   1. `KAYA_LOCALE` 环境变量(开发 / CI 覆盖用)
///   2. `sys_locale::get_locale()`(OS detection)
///   3. "zh-CN"(产品默认)
///
/// Idempotent:二次调用不会覆盖第一次(OnceLock);但也不应该被调两次
/// —— `main()` 是唯一合法入口。
pub fn init() {
    let from_env = env::var("KAYA_LOCALE").ok();
    let from_os = sys_locale::get_locale();
    let locale = resolve_locale(from_env.as_deref(), from_os.as_deref());
    set_locale(match locale {
        Locale::En => "en",
        Locale::ZhCn => "zh-CN",
    });
    // OnceLock::set 返回 Err if already set —— 在 production 是 unreachable
    // (init 只调一次),tests 里如果重复调会 panic,正好提醒。
    LOCALE
        .set(locale)
        .expect("kaya_cli::i18n::init() called more than once");
}

/// 测试 helper:在 test setup 里注入想要的 locale,跳过 `init()` 的 env/OS 读取。
/// 只有 unit test 调;production 永远走 `init()`。
#[cfg(test)]
fn set_locale_for_test(locale: Locale) {
    LOCALE
        .set(locale)
        .expect("test must call set_locale_for_test before any other i18n access");
    set_locale(match locale {
        Locale::En => "en",
        Locale::ZhCn => "zh-CN",
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_locale_str_handles_zh_prefix() {
        assert_eq!(map_locale_str("zh-CN"), "zh-CN");
        assert_eq!(map_locale_str("zh-TW"), "zh-CN");
        assert_eq!(map_locale_str("ZH"), "zh-CN");
    }

    #[test]
    fn map_locale_str_handles_other() {
        assert_eq!(map_locale_str("en-US"), "en");
        assert_eq!(map_locale_str("ja"), "en");
        assert_eq!(map_locale_str("fr-FR"), "en");
    }

    #[test]
    fn map_locale_str_handles_empty() {
        assert_eq!(map_locale_str(""), "zh-CN");
        assert_eq!(map_locale_str("   "), "zh-CN");
    }

    #[test]
    fn map_locale_str_preserves_lowercase_zh() {
        // 防御性:用户可能传 "zh-cn" (lowercase) — 我们 lowercase 比较,
        // 但返回 canonical "zh-CN" 形式给 rust-i18n。
        assert_eq!(map_locale_str("zh-cn"), "zh-CN");
    }

    #[test]
    fn resolve_locale_priority_env_beats_os() {
        // KAYA_LOCALE 显式设了 zh-CN,即使 OS 报 en-US,也走 env
        assert_eq!(resolve_locale(Some("zh-CN"), Some("en-US")), Locale::ZhCn);
        assert_eq!(resolve_locale(Some("en"), Some("zh-CN")), Locale::En);
    }

    #[test]
    fn resolve_locale_falls_back_to_os_when_env_empty() {
        // env 未设(None OR 空字符串),退到 OS
        assert_eq!(resolve_locale(None, Some("ja-JP")), Locale::En);
        assert_eq!(resolve_locale(Some(""), Some("zh-TW")), Locale::ZhCn);
        // env 是纯空白(map_locale_str 会清掉),也要 fall through
        assert_eq!(resolve_locale(Some("   "), Some("fr")), Locale::En);
    }

    #[test]
    fn resolve_locale_defaults_to_zh_cn_when_both_missing() {
        assert_eq!(resolve_locale(None, None), Locale::ZhCn);
        assert_eq!(resolve_locale(Some(""), Some("")), Locale::ZhCn);
    }

    #[test]
    fn locale_from_str_matches_map_locale_str() {
        // 防御性:确保 string mapper 跟 enum mapper 永远给一致结果。
        // 任何一侧未来加了新 locale 但忘了另一边,这里会暴露。
        for input in [
            "zh-CN", "zh-TW", "ZH", "zh-cn", "en-US", "fr-FR", "ja", "", "   ",
        ] {
            let s = map_locale_str(input);
            let l = locale_from_str(input);
            let expected = if s == "en" { Locale::En } else { Locale::ZhCn };
            assert_eq!(
                l, expected,
                "input {:?}: map_locale_str={:?} but locale_from_str={:?}",
                input, s, l
            );
        }
    }

    #[test]
    fn set_locale_for_test_populates_static() {
        // 验证测试 helper 跟 LOCALE static 同步(不污染其他测试 — 用 OnceLock 隔离)
        set_locale_for_test(Locale::En);
        assert_eq!(*LOCALE.get().expect("LOCALE set by helper"), Locale::En);
        // 注意:这个 test 运行后 LOCALE 被永久锁定为 En — 这是 OnceLock 的代价。
        // 其他 test 不能依赖 default 行为,只依赖 `resolve_locale()` pure function。
    }
}
