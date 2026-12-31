// Tauri command wrappers for search-provider configuration.
// LLMState.search_config (Arc<RwLock<SearchProvidersConfig>) is the single
// source of truth; this module owns the `#[tauri::command]` entry points
// the JS frontend invokes.

use tauri::State;

use kaya_core::llm::search_config::{SearchProvidersConfig, TavilyConfig};
use kaya_core::llm::state::LLMState;
use kaya_core::llm::tools::tavily::types::SearchRequest;

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct SearchSetConfigArgs {
    pub tavily_api_key: Option<String>,
    pub tavily_search_enabled: bool,
    pub tavily_extract_enabled: bool,
}

#[tauri::command]
pub async fn search_set_config(
    state: State<'_, LLMState>,
    args: SearchSetConfigArgs,
) -> Result<(), String> {
    let tavily = args
        .tavily_api_key
        .and_then(|k| if k.is_empty() { None } else { Some(k) })
        .map(|api_key| TavilyConfig {
            api_key,
            search_enabled: args.tavily_search_enabled,
            extract_enabled: args.tavily_extract_enabled,
        });
    *state.search_config.write() = SearchProvidersConfig { tavily };
    Ok(())
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct SearchTestConnectionArgs {
    pub tavily_api_key: String,
}

#[tauri::command]
pub async fn search_test_connection(
    state: State<'_, LLMState>,
    args: SearchTestConnectionArgs,
) -> Result<(), String> {
    if args.tavily_api_key.is_empty() {
        return Err("API key 不能为空".into());
    }
    let req = SearchRequest {
        api_key: args.tavily_api_key,
        query: "test".into(),
        max_results: Some(1),
        topic: None,
        time_range: None,
        include_domains: None,
        include_answer: false,
        include_raw_content: false,
        search_depth: "basic".into(),
    };
    let url = format!(
        "{}/search",
        kaya_core::llm::tools::tavily::client::TAVILY_BASE_URL
    );
    let Some(http) = state.tavily_http() else {
        // 代理运行态不可用 → fail closed;固定文案,不回显本地配置细节。
        return Err(kaya_core::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE.to_string());
    };
    http.post_json::<SearchRequest, serde_json::Value>(&url, &req)
        .await
        .map(|_| ())
        // 该命令无回合 locale 上下文(Settings「测试连接」按钮直发),
        // 维持修复前行为:错误文案固定 zh。
        .map_err(|e| e.model_message(kaya_core::llm::locale::Locale::ZhCn))
}
