// crates/kaya-core/src/llm/tools/tavily/mod.rs

pub mod client;
pub mod error;
pub mod extract;
pub mod search;
pub mod types;

use std::sync::Arc;
use tokio::sync::Mutex;

use crate::llm::scrub::ScrubLevel;
use crate::llm::tool_registry::Tool;
use crate::llm::tools::tavily::client::TavilyClient;

use crate::llm::search_config::SearchProvidersConfig;
use extract::TavilyExtractTool;
use search::TavilySearchTool;

/// Build Tavily tools from current config. Returns 0-2 tools.
pub fn build_tools(
    config: &SearchProvidersConfig,
    http: Arc<TavilyClient>,
    scrub_level: Arc<Mutex<ScrubLevel>>,
) -> Vec<Arc<dyn Tool>> {
    let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
    if let Some(tavily) = &config.tavily {
        // Clone scrub_level for each tool explicitly — avoids relying on
        // the order of if-blocks above (which previously moved `scrub_level`
        // into the second tool's constructor).
        if tavily.is_search_ready() {
            tools.push(Arc::new(TavilySearchTool {
                api_key: tavily.api_key.clone(),
                client: http.clone(),
                scrub_level: scrub_level.clone(),
            }));
        }
        if tavily.is_extract_ready() {
            tools.push(Arc::new(TavilyExtractTool {
                api_key: tavily.api_key.clone(),
                client: http,
                scrub_level: scrub_level.clone(),
            }));
        }
    }
    tools
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_tools_empty_when_no_config() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let cfg = SearchProvidersConfig::default();
        let http = Arc::new(TavilyClient::new().unwrap());
        let scrub = Arc::new(Mutex::new(ScrubLevel::Strict));
        let tools = build_tools(&cfg, http, scrub);
        assert_eq!(tools.len(), 0);
    }

    #[test]
    fn build_tools_only_search_when_extract_disabled() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let cfg = SearchProvidersConfig {
            tavily: Some(crate::llm::search_config::TavilyConfig {
                api_key: "tvly-x".into(),
                search_enabled: true,
                extract_enabled: false,
            }),
        };
        let http = Arc::new(TavilyClient::new().unwrap());
        let scrub = Arc::new(Mutex::new(ScrubLevel::Strict));
        let tools = build_tools(&cfg, http, scrub);
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "tavily_search");
    }

    #[test]
    fn build_tools_both_when_both_enabled() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let cfg = SearchProvidersConfig {
            tavily: Some(crate::llm::search_config::TavilyConfig {
                api_key: "tvly-x".into(),
                search_enabled: true,
                extract_enabled: true,
            }),
        };
        let http = Arc::new(TavilyClient::new().unwrap());
        let scrub = Arc::new(Mutex::new(ScrubLevel::Strict));
        let tools = build_tools(&cfg, http, scrub);
        assert_eq!(tools.len(), 2);
    }

    #[test]
    fn build_tools_empty_when_key_empty() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let cfg = SearchProvidersConfig {
            tavily: Some(crate::llm::search_config::TavilyConfig {
                api_key: "".into(),
                search_enabled: true,
                extract_enabled: true,
            }),
        };
        let http = Arc::new(TavilyClient::new().unwrap());
        let scrub = Arc::new(Mutex::new(ScrubLevel::Strict));
        let tools = build_tools(&cfg, http, scrub);
        assert_eq!(tools.len(), 0);
    }

    #[test]
    fn build_tools_empty_when_both_flags_disabled() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let cfg = SearchProvidersConfig {
            tavily: Some(crate::llm::search_config::TavilyConfig {
                api_key: "tvly-x".into(),
                search_enabled: false,
                extract_enabled: false,
            }),
        };
        let http = Arc::new(TavilyClient::new().unwrap());
        let scrub = Arc::new(Mutex::new(ScrubLevel::Strict));
        let tools = build_tools(&cfg, http, scrub);
        assert_eq!(
            tools.len(),
            0,
            "both flags disabled should yield 0 tools even with non-empty key"
        );
    }
}
