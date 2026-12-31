// crates/kaya-core/src/llm/tools/tavily/error.rs

use std::time::Duration;

use crate::llm::locale::Locale;

#[derive(Debug, thiserror::Error)]
pub enum TavilyError {
    #[error("invalid_api_key")]
    InvalidKey,
    #[error("quota_exceeded")]
    QuotaExceeded,
    #[error("rate_limited")]
    RateLimited { retry_after: Option<Duration> },
    #[error("service_unavailable")]
    ServiceUnavailable,
    #[error("bad_request: {0}")]
    BadRequest(String),
    #[error("network: {0}")]
    Network(String),
}

impl TavilyError {
    /// 给模型看的消息(按当回合 locale 中/英)。
    ///
    /// 注意:每条消息的**前缀**是 agent.rs::classify_tavily_execution
    /// 按 locale 反解变体的识别契约,两种语言的前缀都不能动 ——
    /// 只追加后缀。zh 文案保持逐字节不变(下游有测试锁死)。
    pub fn model_message(&self, locale: Locale) -> String {
        match self {
            Self::InvalidKey => {
                if locale.is_zh() {
                    "Tavily API key 无效，请检查 Settings → 联网搜索里的 key 配置".into()
                } else {
                    "Invalid Tavily API key — check the key configured in Settings → Web search"
                        .into()
                }
            }
            Self::QuotaExceeded => {
                if locale.is_zh() {
                    "Tavily 配额已用完，请到 https://tavily.com 充值后再试".into()
                } else {
                    "Tavily quota exhausted — top up at https://tavily.com and try again".into()
                }
            }
            Self::RateLimited {
                retry_after: Some(d),
            } => {
                if locale.is_zh() {
                    format!("Tavily 限流，建议 {} 秒后再试", d.as_secs())
                } else {
                    format!("Tavily rate limited — try again in {} seconds", d.as_secs())
                }
            }
            Self::RateLimited { retry_after: None } => {
                if locale.is_zh() {
                    "Tavily 限流，建议稍后再试".into()
                } else {
                    "Tavily rate limited — try again later".into()
                }
            }
            Self::ServiceUnavailable => {
                if locale.is_zh() {
                    "Tavily 服务暂不可用（已重试 1 次），可稍后再试".into()
                } else {
                    "Tavily service temporarily unavailable (retried once) — try again later".into()
                }
            }
            Self::BadRequest(m) => {
                if locale.is_zh() {
                    format!("Tavily 请求参数错误: {}", m)
                } else {
                    format!("Tavily request parameter error: {}", m)
                }
            }
            // review R1(2026-08-31):post_json_with_retry 对 Network 变体
            // 也会自动重试一次(500ms 退避,见 client.rs),补与
            // ServiceUnavailable 同款说明。开头前缀(zh「Tavily 网络错误:」/
            // en「Tavily network error: 」)是 agent.rs::classify_tavily_execution
            // 的识别契约,不能动 —— 只追加后缀。
            Self::Network(m) => {
                if locale.is_zh() {
                    format!("Tavily 网络错误: {}（已重试 1 次）", m)
                } else {
                    format!("Tavily network error: {} (retried once)", m)
                }
            }
        }
    }

    /// 是否需要 UI toast 通知用户（永久错误需要）
    pub fn is_permanent(&self) -> bool {
        matches!(self, Self::InvalidKey | Self::QuotaExceeded)
    }

    /// LlmEvent metadata 中的稳定 code，供前端不依赖字符串匹配
    pub fn event_code(&self) -> &'static str {
        match self {
            Self::InvalidKey => "tavily_invalid_key",
            Self::QuotaExceeded => "tavily_quota_exceeded",
            Self::RateLimited { .. } => "tavily_rate_limited",
            Self::ServiceUnavailable => "tavily_service_unavailable",
            Self::BadRequest(_) => "tavily_bad_request",
            Self::Network(_) => "tavily_network",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_message_for_all_variants_zh() {
        // 每个变体都过一遍,锁住 model_message 的 zh 输出(避免 future 文案漂移)。
        let cases = [
            (TavilyError::InvalidKey, "Tavily API key 无效"),
            (TavilyError::QuotaExceeded, "Tavily 配额已用完"),
            (
                TavilyError::RateLimited {
                    retry_after: Some(Duration::from_secs(30)),
                },
                "30 秒后再试",
            ),
            (TavilyError::RateLimited { retry_after: None }, "稍后再试"),
            (TavilyError::ServiceUnavailable, "Tavily 服务暂不可用"),
            (TavilyError::BadRequest("bad query".into()), "请求参数错误"),
            (TavilyError::Network("conn refused".into()), "网络错误"),
        ];
        for (err, expected_substring) in cases {
            assert!(
                err.model_message(Locale::ZhCn).contains(expected_substring),
                "model_message(zh) for {:?} should contain {:?}",
                err,
                expected_substring
            );
        }
        // review R1(2026-08-31):ServiceUnavailable 与 Network 都会自动
        // 重试一次(client.rs::post_json_with_retry),文案都需注明。
        assert!(TavilyError::ServiceUnavailable
            .model_message(Locale::ZhCn)
            .contains("已重试 1 次"));
        assert!(TavilyError::Network("x".into())
            .model_message(Locale::ZhCn)
            .contains("已重试 1 次"));
        // 识别契约锁:Network 的 zh 前缀必须仍是「Tavily 网络错误: 」
        // (agent.rs::classify_tavily_execution 按前缀反解变体)。
        assert!(TavilyError::Network("boom".into())
            .model_message(Locale::ZhCn)
            .starts_with("Tavily 网络错误: "));
    }

    #[test]
    fn model_message_for_all_variants_en() {
        // en 分支的逐变体锁:整句 GOLDEN 断言(与 agent_binding.rs 的
        // GOLDEN_ZH/GOLDEN_EN 先例一致),同时锁 agent.rs
        // classify_tavily_execution 的 en 识别前缀。
        assert_eq!(
            TavilyError::InvalidKey.model_message(Locale::En),
            "Invalid Tavily API key — check the key configured in Settings → Web search"
        );
        assert_eq!(
            TavilyError::QuotaExceeded.model_message(Locale::En),
            "Tavily quota exhausted — top up at https://tavily.com and try again"
        );
        assert_eq!(
            TavilyError::RateLimited {
                retry_after: Some(Duration::from_secs(30)),
            }
            .model_message(Locale::En),
            "Tavily rate limited — try again in 30 seconds"
        );
        assert_eq!(
            TavilyError::RateLimited { retry_after: None }.model_message(Locale::En),
            "Tavily rate limited — try again later"
        );
        assert_eq!(
            TavilyError::ServiceUnavailable.model_message(Locale::En),
            "Tavily service temporarily unavailable (retried once) — try again later"
        );
        assert_eq!(
            TavilyError::BadRequest("bad query".into()).model_message(Locale::En),
            "Tavily request parameter error: bad query"
        );
        assert_eq!(
            TavilyError::Network("conn refused".into()).model_message(Locale::En),
            "Tavily network error: conn refused (retried once)"
        );
        // 识别契约锁(en 侧):Network 前缀。
        assert!(TavilyError::Network("boom".into())
            .model_message(Locale::En)
            .starts_with("Tavily network error: "));
    }

    #[test]
    fn is_permanent_only_invalid_key_and_quota() {
        assert!(TavilyError::InvalidKey.is_permanent());
        assert!(TavilyError::QuotaExceeded.is_permanent());
        // 其他都是 transient
        assert!(!TavilyError::RateLimited { retry_after: None }.is_permanent());
        assert!(!TavilyError::ServiceUnavailable.is_permanent());
        assert!(!TavilyError::BadRequest("x".into()).is_permanent());
        assert!(!TavilyError::Network("x".into()).is_permanent());
    }

    #[test]
    fn event_codes_are_stable_strings() {
        // event_code 是稳定 API,前端可能 match "tavily_invalid_key" 这种字符串。
        let cases = [
            (TavilyError::InvalidKey, "tavily_invalid_key"),
            (TavilyError::QuotaExceeded, "tavily_quota_exceeded"),
            (
                TavilyError::RateLimited { retry_after: None },
                "tavily_rate_limited",
            ),
            (
                TavilyError::RateLimited {
                    retry_after: Some(Duration::from_secs(5)),
                },
                "tavily_rate_limited",
            ),
            (
                TavilyError::ServiceUnavailable,
                "tavily_service_unavailable",
            ),
            (TavilyError::BadRequest("x".into()), "tavily_bad_request"),
            (TavilyError::Network("x".into()), "tavily_network"),
        ];
        for (err, expected) in cases {
            assert_eq!(err.event_code(), expected);
        }
    }

    #[test]
    fn error_display() {
        // thiserror #[error] 表达式:验证显示符合预期(下游 / UI 用得到)
        assert_eq!(TavilyError::InvalidKey.to_string(), "invalid_api_key");
        assert_eq!(TavilyError::QuotaExceeded.to_string(), "quota_exceeded");
        assert_eq!(
            TavilyError::ServiceUnavailable.to_string(),
            "service_unavailable"
        );
        assert_eq!(
            TavilyError::BadRequest("oh no".into()).to_string(),
            "bad_request: oh no"
        );
        assert_eq!(
            TavilyError::Network("conn refused".into()).to_string(),
            "network: conn refused"
        );
    }
}
