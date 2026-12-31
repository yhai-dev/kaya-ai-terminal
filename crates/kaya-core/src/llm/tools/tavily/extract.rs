// crates/kaya-core/src/llm/tools/tavily/extract.rs

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::llm::locale::Locale;
use crate::llm::scrub::{scrub_text, ScrubLevel};
use crate::llm::tool_registry::{Tool, ToolError, ToolResult};

use super::client::TavilyClient;
use super::search::{tavily_error_to_tool_error, truncate_with_notice};
use super::types::{ExtractRequest, ExtractResponse};

pub const EXTRACT_MAX_BYTES: usize = 128 * 1024;

pub struct TavilyExtractTool {
    pub api_key: String,
    pub client: Arc<TavilyClient>,
    pub scrub_level: Arc<Mutex<ScrubLevel>>,
}

#[async_trait]
impl Tool for TavilyExtractTool {
    fn name(&self) -> &str {
        "tavily_extract"
    }

    fn description(&self, locale: Locale) -> std::borrow::Cow<'_, str> {
        // zh 文案逐字节锁定(下游 Round-117 测试断言中文字面量)。
        if locale.is_zh() {
            std::borrow::Cow::Borrowed(
                "抓取 URL 的完整正文。输入 1-20 个 URL 数组，返回每个 URL 清洗后的文本（去广告/导航/页脚）。\
                 **用户直接给了 URL、要你读 / 总结 / 抓取某字段时直接调用,无需先走 tavily_search**。\
                 也适用于 tavily_search 拿到候选 URL 后精读某一条 —— **但 search snippet 已经能回答时不要再调本工具**,直接基于 snippet 回答。\
                 **不要因为是连续对话或上一轮搜索过就默认调用本工具；每一轮都要独立判断当前消息是否真的需要抓 URL**。\
                 单次最多 20 个 URL，单次结果总上限 128KB。"
            )
        } else {
            std::borrow::Cow::Borrowed(
                "Fetch the full body text of URLs. Input an array of 1-20 URLs; returns the cleaned text of each URL (ads / navigation / footers stripped). \
                 **When the user gives you a URL directly and asks you to read / summarize / extract a field, call this tool directly — no need to run tavily_search first**. \
                 Also suitable for close-reading a specific candidate URL returned by tavily_search — **but if the search snippet already answers the question, do not call this tool**, answer from the snippet. \
                 **Do not default to calling this tool just because the conversation is ongoing or a previous turn searched; re-evaluate each message independently to decide whether fetching a URL is truly needed**. \
                 At most 20 URLs per call; total result cap 128KB per call."
            )
        }
    }

    fn parameters_schema(&self, locale: Locale) -> Value {
        // zh 参数文案逐字节锁定。
        json!({
            "type": "object",
            "properties": {
                "urls": {
                    "type": "array",
                    "items": {"type": "string", "format": "uri"},
                    "minItems": 1, "maxItems": 20,
                    "description": if locale.is_zh() {
                        "要抓取的 URL 列表（1-20 个）"
                    } else {
                        "List of URLs to fetch (1-20)"
                    }
                }
            },
            "required": ["urls"]
        })
    }

    async fn execute(
        &self,
        args: Value,
        abort_rx: tokio::sync::watch::Receiver<bool>,
        locale: Locale,
    ) -> Result<ToolResult, ToolError> {
        // review R2 W3(2026-08-31):abort fast-path —— ⏹ 已按下则不发 HTTP。
        if *abort_rx.borrow() {
            return Err(ToolError::Aborted);
        }
        let urls: Vec<String> = args
            .get("urls")
            .and_then(|v| v.as_array())
            .ok_or_else(|| ToolError::InvalidArgs("missing 'urls'".into()))?
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        if urls.is_empty() {
            return Err(ToolError::InvalidArgs(if locale.is_zh() {
                "'urls' 不能为空".into()
            } else {
                "'urls' must not be empty".into()
            }));
        }
        if urls.len() > 20 {
            return Err(ToolError::InvalidArgs(if locale.is_zh() {
                format!("最多 20 个 URL，传入了 {}", urls.len())
            } else {
                format!("at most 20 URLs allowed, got {}", urls.len())
            }));
        }

        let req = ExtractRequest {
            api_key: self.api_key.clone(),
            urls,
        };

        let url = self.client.url_for("/extract");
        // review R2 W3(2026-08-31):同 tavily_search —— HTTP 调用(含内部
        // 429/网络退避 sleep)整体与 abort race,⏹ 胜出即 drop future
        // 取消在途请求,立即落定 `ToolError::Aborted`。
        let resp: ExtractResponse = tokio::select! {
            biased;
            _ = super::client::wait_for_abort(abort_rx) => return Err(ToolError::Aborted),
            r = self.client.post_json_with_retry(&url, &req) => {
                r.map_err(|e| tavily_error_to_tool_error(e, locale))?
            }
        };

        // 格式化
        let mut output = String::new();
        for r in &resp.results {
            output.push_str(&format!("## {}\n\n{}\n\n---\n\n", r.url, r.raw_content));
        }
        for f in &resp.failed_results {
            if locale.is_zh() {
                output.push_str(&format!("## {} （抓取失败: {}）\n\n", f.url, f.error));
            } else {
                output.push_str(&format!("## {} (fetch failed: {})\n\n", f.url, f.error));
            }
        }
        if resp.results.is_empty() && resp.failed_results.is_empty() {
            output.push_str(if locale.is_zh() {
                "(无结果)"
            } else {
                "(no results)"
            });
        }

        // 截断
        let truncated_flag = output.len() > EXTRACT_MAX_BYTES;
        if truncated_flag {
            output = truncate_with_notice(
                &output,
                EXTRACT_MAX_BYTES,
                if locale.is_zh() {
                    "【结果已截断到 128KB】"
                } else {
                    "[Results truncated to 128KB]"
                },
                locale,
            );
        }

        // Scrub
        let level = *self.scrub_level.lock().await;
        let scrubbed = scrub_text(&output, level);
        let redactions_count: usize = scrubbed.redactions.iter().map(|r| r.count).sum();

        Ok(ToolResult {
            output: scrubbed.text,
            metadata: Some(json!({
                "policyStage": "tavily_extract",
                "resultCount": resp.results.len(),
                "failedCount": resp.failed_results.len(),
                "redactions": redactions_count,
                "truncated": truncated_flag,
            })),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::scrub::ScrubLevel;
    use crate::llm::tool_registry::dummy_abort_rx;
    use serde_json::json;
    use std::sync::Arc;
    use tokio::sync::Mutex;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn make_tool() -> TavilyExtractTool {
        // 不发 HTTP 的测试用 —— wiremock 启动后会替换。
        TavilyExtractTool {
            api_key: "test-key".into(),
            client: Arc::new(TavilyClient::new().unwrap()),
            scrub_level: Arc::new(Mutex::new(ScrubLevel::Strict)),
        }
    }

    async fn make_tool_with_mock(server: &MockServer, scrub: ScrubLevel) -> TavilyExtractTool {
        TavilyExtractTool {
            api_key: "tvly-test".into(),
            client: Arc::new(TavilyClient::with_base_url(server.uri()).unwrap()),
            scrub_level: Arc::new(Mutex::new(scrub)),
        }
    }

    #[tokio::test]
    async fn execute_rejects_empty_urls() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let tool = make_tool();
        let result = tool
            .execute(json!({"urls": []}), dummy_abort_rx(), Locale::ZhCn)
            .await;
        match result {
            Err(ToolError::InvalidArgs(msg)) => {
                assert!(msg.contains("不能为空"), "msg was: {}", msg)
            }
            other => panic!("expected InvalidArgs, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn execute_rejects_too_many_urls() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let tool = make_tool();
        let urls: Vec<String> = (0..25).map(|i| format!("https://e/{}", i)).collect();
        let result = tool
            .execute(json!({"urls": urls}), dummy_abort_rx(), Locale::ZhCn)
            .await;
        match result {
            Err(ToolError::InvalidArgs(msg)) => {
                assert!(msg.contains("最多 20 个 URL"), "msg was: {}", msg);
                assert!(
                    msg.contains("25"),
                    "msg should include actual count: {}",
                    msg
                );
            }
            other => panic!("expected InvalidArgs, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn execute_rejects_missing_urls() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let tool = make_tool();
        let r = tool
            .execute(json!({}), dummy_abort_rx(), Locale::ZhCn)
            .await;
        match r {
            Err(ToolError::InvalidArgs(msg)) => assert!(msg.contains("missing 'urls'")),
            other => panic!("expected InvalidArgs missing, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn execute_rejects_non_array_urls() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let tool = make_tool();
        let r = tool
            .execute(json!({"urls": "https://x"}), dummy_abort_rx(), Locale::ZhCn)
            .await;
        match r {
            Err(ToolError::InvalidArgs(msg)) => assert!(msg.contains("missing 'urls'")),
            other => panic!("expected InvalidArgs missing, got {:?}", other),
        }
    }

    #[test]
    fn extract_scrubs_secrets_in_content() {
        let s = "在博客里写：my key sk-abcdefghijklmnopqrstuvwxyz1234";
        let r = scrub_text(s, ScrubLevel::Strict);
        assert!(r.text.contains("[REDACTED:"));
    }

    // ─── execute() 路径 + wiremock ───────────────────────────────

    #[tokio::test]
    async fn execute_happy_path_renders_results() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/extract"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [
                    {"url": "https://a", "raw_content": "content A"}
                ],
                "failed_results": []
            })))
            .mount(&server)
            .await;
        let tool = make_tool_with_mock(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(
                json!({"urls": ["https://a"]}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(r.output.contains("https://a"));
        assert!(r.output.contains("content A"));
        let meta = r.metadata.expect("metadata present");
        assert_eq!(meta["policyStage"], "tavily_extract");
        assert_eq!(meta["resultCount"], 1);
        assert_eq!(meta["failedCount"], 0);
        assert_eq!(meta["truncated"], false);
    }

    #[tokio::test]
    async fn execute_renders_failed_results_block() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [],
                "failed_results": [
                    {"url": "https://x", "error": "fetch timeout"}
                ]
            })))
            .mount(&server)
            .await;
        let tool = make_tool_with_mock(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(
                json!({"urls": ["https://x"]}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(r.output.contains("fetch timeout"));
        assert!(r.output.contains("抓取失败"));
        assert_eq!(r.metadata.unwrap()["failedCount"], 1);
    }

    #[tokio::test]
    async fn execute_no_results_no_failures_shows_placeholder() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [],
                "failed_results": []
            })))
            .mount(&server)
            .await;
        let tool = make_tool_with_mock(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(
                json!({"urls": ["https://x"]}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(r.output.contains("无结果"));
    }

    #[tokio::test]
    async fn execute_truncates_when_output_exceeds_128kb() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [
                    {"url": "https://x", "raw_content": "a".repeat(200_000)}
                ],
                "failed_results": []
            })))
            .mount(&server)
            .await;
        let tool = make_tool_with_mock(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(
                json!({"urls": ["https://x"]}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(r.output.contains("已截断"));
        assert_eq!(r.metadata.unwrap()["truncated"], true);
    }

    #[tokio::test]
    async fn execute_scrubs_secrets_in_extracted_text() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [
                    {"url": "https://x", "raw_content": "key: AKIAIOSFODNN7EXAMPLE leaked"}
                ],
                "failed_results": []
            })))
            .mount(&server)
            .await;
        let tool = make_tool_with_mock(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(
                json!({"urls": ["https://x"]}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        assert!(!r.output.contains("AKIAIOSFODNN7EXAMPLE"));
        assert_eq!(r.metadata.unwrap()["redactions"], 1);
    }

    #[tokio::test]
    async fn execute_propagates_invalid_key() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let tool = make_tool_with_mock(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(
                json!({"urls": ["https://x"]}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        assert!(matches!(r, Err(ToolError::Execution(_))));
    }

    #[tokio::test]
    async fn execute_filters_non_string_array_items() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // urls 数组含数字 → filter_map as_str 后丢弃,空数组 → InvalidArgs 空。
        let tool = make_tool();
        let r = tool
            .execute(json!({"urls": [42, true]}), dummy_abort_rx(), Locale::ZhCn)
            .await;
        match r {
            Err(ToolError::InvalidArgs(msg)) => assert!(msg.contains("不能为空")),
            other => panic!("expected InvalidArgs, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn execute_succeeds_with_max_20_urls() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/extract"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [],
                "failed_results": []
            })))
            .mount(&server)
            .await;
        let tool = make_tool_with_mock(&server, ScrubLevel::Strict).await;
        let urls: Vec<String> = (0..20).map(|i| format!("https://e/{}", i)).collect();
        let r = tool
            .execute(json!({"urls": urls}), dummy_abort_rx(), Locale::ZhCn)
            .await;
        assert!(r.is_ok());
    }

    // ── Round-117 Task 5: tavily_extract description must document direct URL is allowed ──

    #[test]
    fn tavily_extract_description_allows_direct_url_without_search() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // Round-117 Task 5 §Step 4: tavily_extract.description() must
        // explicitly tell the model that the user can supply URLs
        // directly — no need to run tavily_search first. Closes the
        // gap where the model did an unnecessary search before fetching
        // a known URL.
        let tool = TavilyExtractTool {
            api_key: "tvly-test".into(),
            client: Arc::new(TavilyClient::new().unwrap()),
            scrub_level: Arc::new(Mutex::new(ScrubLevel::Strict)),
        };
        let desc = tool.description(Locale::ZhCn);
        assert!(
            desc.contains("用户直接给了 URL") || desc.contains("无需先走 tavily_search"),
            "tavily_extract.description() must document the direct-URL path. \
             Current description: {desc}"
        );
    }

    #[test]
    fn tavily_extract_description_warns_against_default_extract_in_follow_up() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // Companion to the tavily_search follow-up regression guard:
        // after tavily_search is used in a previous turn, the model
        // should not default to tavily_extract on a general follow-up
        // question. Only extract when the user supplied URLs or when
        // search snippets are genuinely insufficient.
        let tool = TavilyExtractTool {
            api_key: "tvly-test".into(),
            client: Arc::new(TavilyClient::new().unwrap()),
            scrub_level: Arc::new(Mutex::new(ScrubLevel::Strict)),
        };
        let desc = tool.description(Locale::ZhCn);
        assert!(
            desc.contains("不要") && (desc.contains("连续对话") || desc.contains("上一轮")),
            "tavily_extract.description() must warn the model NOT to default to \
             extract in follow-up turns. Current description: {desc}"
        );
    }

    // ─── 本地化(R2+R3):description 与 execute 输出按 locale 出中/英 ───

    #[test]
    fn tavily_extract_schema_localizes_urls_description() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let zh = make_tool().parameters_schema(Locale::ZhCn);
        let en = make_tool().parameters_schema(Locale::En);
        assert_eq!(
            zh["properties"]["urls"]["description"].as_str().unwrap(),
            "要抓取的 URL 列表（1-20 个）"
        );
        assert_eq!(
            en["properties"]["urls"]["description"].as_str().unwrap(),
            "List of URLs to fetch (1-20)"
        );
    }

    #[test]
    fn tavily_extract_description_golden_both_locales() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // GOLDEN_ZH/GOLDEN_EN 整句锁定(先例:agent_binding.rs)。
        // zh 逐字节不动(上游 Round-117 测试依赖其中的中文字面量)。
        const GOLDEN_ZH: &str = "抓取 URL 的完整正文。输入 1-20 个 URL 数组，返回每个 URL 清洗后的文本（去广告/导航/页脚）。**用户直接给了 URL、要你读 / 总结 / 抓取某字段时直接调用,无需先走 tavily_search**。也适用于 tavily_search 拿到候选 URL 后精读某一条 —— **但 search snippet 已经能回答时不要再调本工具**,直接基于 snippet 回答。**不要因为是连续对话或上一轮搜索过就默认调用本工具；每一轮都要独立判断当前消息是否真的需要抓 URL**。单次最多 20 个 URL，单次结果总上限 128KB。";
        const GOLDEN_EN: &str = "Fetch the full body text of URLs. Input an array of 1-20 URLs; returns the cleaned text of each URL (ads / navigation / footers stripped). **When the user gives you a URL directly and asks you to read / summarize / extract a field, call this tool directly — no need to run tavily_search first**. Also suitable for close-reading a specific candidate URL returned by tavily_search — **but if the search snippet already answers the question, do not call this tool**, answer from the snippet. **Do not default to calling this tool just because the conversation is ongoing or a previous turn searched; re-evaluate each message independently to decide whether fetching a URL is truly needed**. At most 20 URLs per call; total result cap 128KB per call.";
        let tool = TavilyExtractTool {
            api_key: "tvly-test".into(),
            client: Arc::new(TavilyClient::new().unwrap()),
            scrub_level: Arc::new(Mutex::new(ScrubLevel::Strict)),
        };
        assert_eq!(tool.description(Locale::ZhCn), GOLDEN_ZH);
        assert_eq!(tool.description(Locale::En), GOLDEN_EN);
    }

    #[tokio::test]
    async fn execute_rejects_empty_urls_en() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let tool = make_tool();
        let result = tool
            .execute(json!({"urls": []}), dummy_abort_rx(), Locale::En)
            .await;
        match result {
            Err(ToolError::InvalidArgs(msg)) => {
                assert!(msg.contains("must not be empty"), "msg was: {}", msg)
            }
            other => panic!("expected InvalidArgs, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn execute_rejects_too_many_urls_en() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let tool = make_tool();
        let urls: Vec<String> = (0..25).map(|i| format!("https://e/{}", i)).collect();
        let result = tool
            .execute(json!({"urls": urls}), dummy_abort_rx(), Locale::En)
            .await;
        match result {
            Err(ToolError::InvalidArgs(msg)) => {
                assert!(msg.contains("at most 20 URLs"), "msg was: {}", msg);
                assert!(
                    msg.contains("25"),
                    "msg should include actual count: {}",
                    msg
                );
            }
            other => panic!("expected InvalidArgs, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn execute_en_renders_failed_results_block() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [],
                "failed_results": [
                    {"url": "https://x", "error": "fetch timeout"}
                ]
            })))
            .mount(&server)
            .await;
        let tool = make_tool_with_mock(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(json!({"urls": ["https://x"]}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap();
        assert!(r.output.contains("fetch timeout"));
        assert!(r.output.contains("fetch failed"));
        assert!(!r.output.contains("抓取失败"));
    }

    #[tokio::test]
    async fn execute_en_no_results_shows_english_placeholder() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [],
                "failed_results": []
            })))
            .mount(&server)
            .await;
        let tool = make_tool_with_mock(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(json!({"urls": ["https://x"]}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap();
        assert!(r.output.contains("(no results)"));
        assert!(!r.output.contains("无结果"));
    }

    #[tokio::test]
    async fn execute_en_truncates_with_english_notice() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [
                    {"url": "https://x", "raw_content": "a".repeat(200_000)}
                ],
                "failed_results": []
            })))
            .mount(&server)
            .await;
        let tool = make_tool_with_mock(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(json!({"urls": ["https://x"]}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap();
        assert!(r.output.contains("[Results truncated to 128KB]"));
        assert!(r.output.contains("characters omitted"));
        assert_eq!(r.metadata.unwrap()["truncated"], true);
    }

    // ─── review R2 W3(2026-08-31):abort 行为(fast-path + 退避中 ⏹)─────

    #[tokio::test]
    async fn execute_returns_aborted_immediately_when_abort_already_signaled() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // fast-path:abort 已按下 → 不进 HTTP,立即 ToolError::Aborted。
        let server = MockServer::start().await;
        let tool = make_tool_with_mock(&server, ScrubLevel::Strict).await;
        let (tx, rx) = tokio::sync::watch::channel(true);
        drop(tx);
        let r = tool
            .execute(json!({"urls": ["https://a"]}), rx, Locale::ZhCn)
            .await;
        assert!(
            matches!(r, Err(ToolError::Aborted)),
            "expected Aborted, got {r:?}"
        );
        assert!(
            server.received_requests().await.unwrap().is_empty(),
            "aborted execute must not fire any HTTP request"
        );
    }

    #[tokio::test]
    async fn execute_abort_during_network_backoff_settles_immediately() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // 418 → "unexpected status" 归 Network 变体 → 500ms 退避重试。
        // 退避期间按 ⏹ 立即落定 Aborted,重试请求不再发出(服务器只收到
        // 1 个请求)。若退避不挂 abort,结果会是 Execution 而非 Aborted。
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(418))
            .mount(&server)
            .await;
        let tool = make_tool_with_mock(&server, ScrubLevel::Strict).await;
        let (abort_tx, abort_rx) = tokio::sync::watch::channel(false);
        let handle = tokio::spawn(async move {
            tool.execute(json!({"urls": ["https://a"]}), abort_rx, Locale::ZhCn)
                .await
        });
        // 等首个请求到达服务器(此刻客户端已进入 500ms 退避 sleep)。
        for _ in 0..2000 {
            if server
                .received_requests()
                .await
                .map(|r| r.len())
                .unwrap_or(0)
                >= 1
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        abort_tx.send(true).unwrap();
        let r = handle.await.unwrap();
        assert!(
            matches!(r, Err(ToolError::Aborted)),
            "expected Aborted, got {r:?}"
        );
        // 500ms 退避窗口过后仍无第二个请求 → 退避确实被 drop 取消。
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            1,
            "backoff sleep must be cancelled on abort — no retry request"
        );
    }
}
