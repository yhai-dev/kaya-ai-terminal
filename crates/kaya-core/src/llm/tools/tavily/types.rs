// crates/kaya-core/src/llm/tools/tavily/types.rs

use serde::{Deserialize, Serialize};

// ========== /search ==========

#[derive(Debug, Clone, Serialize)]
pub struct SearchRequest {
    pub api_key: String,
    pub query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_results: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_range: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_domains: Option<Vec<String>>,
    pub include_answer: bool,
    pub include_raw_content: bool,
    pub search_depth: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SearchResponse {
    pub query: String,
    pub results: Vec<SearchResult>,
    #[serde(default)]
    pub answer: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub content: String,
    pub score: f64,
    #[serde(default)]
    pub raw_content: Option<String>,
}

// ========== /extract ==========

#[derive(Debug, Clone, Serialize)]
pub struct ExtractRequest {
    pub api_key: String,
    pub urls: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ExtractResponse {
    pub results: Vec<ExtractResult>,
    #[serde(default)]
    pub failed_results: Vec<FailedResult>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ExtractResult {
    pub url: String,
    pub raw_content: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FailedResult {
    pub url: String,
    pub error: String,
}
