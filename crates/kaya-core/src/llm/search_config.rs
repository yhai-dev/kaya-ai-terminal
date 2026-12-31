// crates/kaya-core/src/llm/search_config.rs

use serde::{Deserialize, Serialize};

#[derive(Default, Clone, Debug, Serialize, Deserialize)]
pub struct SearchProvidersConfig {
    pub tavily: Option<TavilyConfig>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TavilyConfig {
    pub api_key: String,
    pub search_enabled: bool,
    pub extract_enabled: bool,
}

impl TavilyConfig {
    pub fn is_search_ready(&self) -> bool {
        !self.api_key.is_empty() && self.search_enabled
    }
    pub fn is_extract_ready(&self) -> bool {
        !self.api_key.is_empty() && self.extract_enabled
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_ready_requires_key_and_flag() {
        assert!(!TavilyConfig {
            api_key: "".into(),
            search_enabled: true,
            extract_enabled: false
        }
        .is_search_ready());
        assert!(!TavilyConfig {
            api_key: "tvly-x".into(),
            search_enabled: false,
            extract_enabled: false
        }
        .is_search_ready());
        assert!(TavilyConfig {
            api_key: "tvly-x".into(),
            search_enabled: true,
            extract_enabled: false
        }
        .is_search_ready());
    }

    #[test]
    fn default_config_is_empty() {
        let c = SearchProvidersConfig::default();
        assert!(c.tavily.is_none());
    }
}
