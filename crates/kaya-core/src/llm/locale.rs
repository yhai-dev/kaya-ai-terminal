//! Locale 类型 + 单一权威 BCP-47 映射规则(TS 镜像)。
//!
//! Frontend 端同款规则见 `src/lib/locale.ts::mapSystemLocale`。
//! 两处必须保持完全一致 —— Rust 端消费 `ChatOptions.locale`,
//! frontend 端在 boot 时用同一规则映射 OS locale。两边规则
//! 不一致会导致用户看到的 UI 跟 LLM 回复的语言不同步。
//!
//! spec: docs/superpowers/specs/2026-07-04-i18n-design.md §4 row 11

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Locale {
    #[serde(rename = "zh-CN")]
    #[default]
    ZhCn,
    #[serde(rename = "en")]
    En,
}

impl Locale {
    pub fn from_system(s: &str) -> Self {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Locale::ZhCn;
        }
        if trimmed.to_lowercase().starts_with("zh") {
            Locale::ZhCn
        } else {
            Locale::En
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Locale::ZhCn => "zh-CN",
            Locale::En => "en",
        }
    }

    pub fn is_zh(&self) -> bool {
        matches!(self, Locale::ZhCn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_or_whitespace_defaults_to_zh_cn() {
        assert_eq!(Locale::from_system(""), Locale::ZhCn);
        assert_eq!(Locale::from_system("   "), Locale::ZhCn);
    }

    #[test]
    fn zh_prefix_maps_to_zh_cn() {
        assert_eq!(Locale::from_system("zh-CN"), Locale::ZhCn);
        assert_eq!(Locale::from_system("zh-TW"), Locale::ZhCn);
        assert_eq!(Locale::from_system("ZH"), Locale::ZhCn);
    }

    #[test]
    fn other_locales_map_to_en() {
        assert_eq!(Locale::from_system("en"), Locale::En);
        assert_eq!(Locale::from_system("en-US"), Locale::En);
        assert_eq!(Locale::from_system("ja-JP"), Locale::En);
        assert_eq!(Locale::from_system("fr-FR"), Locale::En);
    }

    #[test]
    fn serde_round_trip() {
        for loc in [Locale::ZhCn, Locale::En] {
            let s = serde_json::to_string(&loc).unwrap();
            let back: Locale = serde_json::from_str(&s).unwrap();
            assert_eq!(back, loc);
        }
    }

    #[test]
    fn serde_snake_case_wire_format() {
        // Frontend 通过 ChatOptions.locale 传 snake_case "zh-cn" / "en" —
        // 等等,我们用的 kebab-case。锁定 wire format 防止以后改字段名
        // 时 snake_case <-> kebab-case 漂移导致两端 mismatch。
        assert_eq!(serde_json::to_string(&Locale::ZhCn).unwrap(), "\"zh-CN\"");
        assert_eq!(serde_json::to_string(&Locale::En).unwrap(), "\"en\"");
    }

    #[test]
    fn default_is_zh_cn() {
        assert_eq!(Locale::default(), Locale::ZhCn);
    }

    #[test]
    fn as_str_returns_bcp47_wire_format() {
        assert_eq!(Locale::ZhCn.as_str(), "zh-CN");
        assert_eq!(Locale::En.as_str(), "en");
    }

    #[test]
    fn is_zh_matches_only_zh_cn() {
        assert!(Locale::ZhCn.is_zh());
        assert!(!Locale::En.is_zh());
    }
}
