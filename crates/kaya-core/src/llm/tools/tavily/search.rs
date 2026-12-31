// crates/kaya-core/src/llm/tools/tavily/search.rs

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::llm::locale::Locale;
use crate::llm::scrub::{scrub_text, ScrubLevel};
use crate::llm::tool_registry::{Tool, ToolError, ToolResult};

use super::client::TavilyClient;
use super::error::TavilyError;
use super::types::{SearchRequest, SearchResponse};

pub const SEARCH_MAX_BYTES: usize = 32 * 1024;

pub struct TavilySearchTool {
    pub api_key: String,
    pub client: Arc<TavilyClient>,
    pub scrub_level: Arc<Mutex<ScrubLevel>>,
}

#[async_trait]
impl Tool for TavilySearchTool {
    fn name(&self) -> &str {
        "tavily_search"
    }

    fn description(&self, locale: Locale) -> std::borrow::Cow<'_, str> {
        // zh 文案逐字节锁定(下游 Round-117 测试断言中文字面量)。
        if locale.is_zh() {
            std::borrow::Cow::Borrowed(
                "联网搜索 Tavily。输入关键词返回 Top N 条结果（标题 + URL + 摘要）。\
                 **只在以下情况调用**:\
                 1. 用户**明确要求联网搜索**;\
                 2. 问题是**训练数据截止之后的强时效事实**(e.g. 现在 AAPL 股价 / 今天天气 / 最新 release 版本);\
                 3. 用户给了主题描述、目的是要**直接拿到一个或多个外部链接**(e.g. 用户说\"找一下 X 的官网\" / \"X 的 GitHub repo\" / \"X 的 release notes\") —— 不要用本工具找\"Python 教程 / OAuth 入门文章\"这类稳定概念资料。\
                 **不要因为是连续对话或上一轮调用过本工具就默认搜索；每一轮都要独立判断当前消息是否需要搜索**。\
                 **不要用来回答本机状态类问题**(当前目录 / 已装软件版本 / 当前 shell)—— \
                 这些走 LOCAL 路径用 probe_env / run_shell。**也不要查稳定 how-to**(如何安装 gh / \
                 怎么配 ssh)—— 直接回答。\
                 典型工作流：如果确定要搜索，先用本工具搜索,**snippet 已能回答时立即停止**,如需精读某条结果再用 tavily_extract 抓全文。\
                 单次结果上限 32KB。",
            )
        } else {
            std::borrow::Cow::Borrowed(
                "Web search via Tavily. Given keywords, returns the top N results (title + URL + snippet). \
                 **Only call this when**: \
                 1. the user **explicitly asks for a web search**; \
                 2. the question is about **strongly time-sensitive facts past your training cutoff** (e.g. current AAPL stock price / today's weather / latest release version); \
                 3. the user describes a topic and wants **one or more external links directly** (e.g. \"find the official site of X\" / \"X's GitHub repo\" / \"X's release notes\") — do NOT use this tool to find stable conceptual material like \"Python tutorials / OAuth intro articles\". \
                 **Do not default to searching just because the conversation is ongoing or a previous turn used this tool; re-evaluate each message independently**. \
                 **Do not use it for local machine state questions** (current directory / installed software versions / current shell) — \
                 those go through the LOCAL path with probe_env / run_shell. **Also do not look up stable how-tos** (how to install gh / \
                 how to configure ssh) — answer directly. \
                 Typical workflow: if a search is warranted, search with this tool first, **stop as soon as the snippets answer the question**, and only use tavily_extract to fetch the full text of a specific result when deeper reading is needed. \
                 Single-call result cap: 32KB.",
            )
        }
    }

    fn parameters_schema(&self, locale: Locale) -> Value {
        // zh 参数文案逐字节锁定(下游 schema 测试断言「默认关」等中文字面量)。
        if locale.is_zh() {
            json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "搜索关键词，建议 2-8 个词，避免问句"
                    },
                    "max_results": {
                        "type": "integer", "minimum": 1, "maximum": 20, "default": 5,
                        "description": "返回结果数量，越多越慢越费钱"
                    },
                    "topic": {
                        "type": "string", "enum": ["general", "news"], "default": "general",
                        "description": "general = 全网；news = 偏新闻源"
                    },
                    "time_range": {
                        "type": "string", "enum": ["day", "week", "month", "year"],
                        "description": "限制发布时间范围（可省）"
                    },
                    "include_domains": {
                        "type": "array", "items": {"type": "string"},
                        "description": "白名单域名（可省）"
                    },
                    "include_answer": {
                        "type": "boolean", "default": false,
                        "description": "是否要求 Tavily 附带一段 LLM-friendly 综合回答(从结果里抽取)。\
                                       打开会多花一次远端 LLM 调用、可能与你的 tool_use 形成二次幻觉 ——\
                                       默认关掉;只有当你拿到的 result 列表有 'read_more_in_extract' 提示、\
                                       又不想再 tavily_extract 时,才打开它。"
                    },
                    "search_depth": {
                        "type": "string", "enum": ["basic", "advanced"], "default": "basic",
                        "description": "basic = 快/便宜;advanced = 更深,会做 follow-up 搜索,慢且费钱。\
                                       对时效性问题(最新版本 / 今天新闻)先用 basic,结果不满意再切 advanced。"
                    }
                },
                "required": ["query"]
            })
        } else {
            json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Search keywords; 2-8 words recommended, avoid question sentences"
                    },
                    "max_results": {
                        "type": "integer", "minimum": 1, "maximum": 20, "default": 5,
                        "description": "Number of results to return; more results = slower and costlier"
                    },
                    "topic": {
                        "type": "string", "enum": ["general", "news"], "default": "general",
                        "description": "general = whole web; news = news-leaning sources"
                    },
                    "time_range": {
                        "type": "string", "enum": ["day", "week", "month", "year"],
                        "description": "Limit the publish time range (optional)"
                    },
                    "include_domains": {
                        "type": "array", "items": {"type": "string"},
                        "description": "Domain whitelist (optional)"
                    },
                    "include_answer": {
                        "type": "boolean", "default": false,
                        "description": "Whether to ask Tavily to attach an LLM-friendly synthesized answer (extracted from the results). \
                                       Enabling it costs an extra remote LLM call and may create a second hallucination layer alongside your own tool_use — \
                                       default off; only enable it when the result list you got carries a 'read_more_in_extract' hint \
                                       and you don't want to call tavily_extract again."
                    },
                    "search_depth": {
                        "type": "string", "enum": ["basic", "advanced"], "default": "basic",
                        "description": "basic = fast/cheap; advanced = deeper, performs follow-up searches, slow and costly. \
                                       For time-sensitive questions (latest version / today's news), start with basic and switch to advanced only if the results are unsatisfactory."
                    }
                },
                "required": ["query"]
            })
        }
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
        let query = args
            .get("query")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidArgs("missing 'query'".into()))?;
        if query.is_empty() {
            return Err(ToolError::InvalidArgs(if locale.is_zh() {
                "'query' 不能为空".into()
            } else {
                "'query' must not be empty".into()
            }));
        }

        let req = SearchRequest {
            api_key: self.api_key.clone(),
            query: query.to_string(),
            max_results: args
                .get("max_results")
                .and_then(|v| v.as_u64())
                .map(|n| n as u8),
            topic: args.get("topic").and_then(|v| v.as_str()).map(String::from),
            time_range: args
                .get("time_range")
                .and_then(|v| v.as_str())
                .map(String::from),
            include_domains: args
                .get("include_domains")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                }),
            // Round-60 (2026-06-29): expose Tavily's two most useful
            // advanced knobs to the LLM. Defaults stay conservative
            // (no Tavily-side answer, basic depth) so the LLM only
            // opts in when it knows the result list is insufficient.
            include_answer: args
                .get("include_answer")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            include_raw_content: false,
            search_depth: args
                .get("search_depth")
                .and_then(|v| v.as_str())
                .unwrap_or("basic")
                .to_string(),
        };

        let url = self.client.url_for("/search");
        // review R2 W3(2026-08-31):此前 `_abort_rx` 被弃用,429 退避
        // (封顶 30s)+ 30s 请求超时期间按 ⏹ 要干等 ≈60s 才被 agent loop
        // 下一轮看到。现在把 HTTP 调用(含内部退避 sleep)整体与 abort
        // race:abort 胜出即 drop future —— 退避 sleep 与在途 reqwest
        // 请求一起取消,立即落定 `ToolError::Aborted`(与 run_shell /
        // agent.rs 握手期的 "drop the future" 取消策略同款;biased 保证
        // ⏹ 优先于响应到达)。
        let resp: SearchResponse = tokio::select! {
            biased;
            _ = super::client::wait_for_abort(abort_rx) => return Err(ToolError::Aborted),
            r = self.client.post_json_with_retry(&url, &req) => {
                r.map_err(|e| tavily_error_to_tool_error(e, locale))?
            }
        };

        // 格式化
        let mut output = String::new();
        if let Some(answer) = &resp.answer {
            if locale.is_zh() {
                output.push_str(&format!("**Tavily 综合回答**：{}\n\n", answer));
            } else {
                output.push_str(&format!("**Tavily answer**: {}\n\n", answer));
            }
        }
        for (i, r) in resp.results.iter().enumerate() {
            output.push_str(&format!(
                "{}. [{}]({})\n   {}\n\n",
                i + 1,
                r.title,
                r.url,
                r.content
            ));
        }
        if resp.results.is_empty() && resp.answer.is_none() {
            output.push_str(if locale.is_zh() {
                "(无结果)"
            } else {
                "(no results)"
            });
        }

        // 截断
        let truncated_flag = output.len() > SEARCH_MAX_BYTES;
        if truncated_flag {
            output = truncate_with_notice(
                &output,
                SEARCH_MAX_BYTES,
                if locale.is_zh() {
                    "【结果已截断到 32KB。如需某条详情请用 tavily_extract 精读该 URL】"
                } else {
                    "[Results truncated to 32KB. Use tavily_extract to read a specific URL in full]"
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
                "policyStage": "tavily_search",
                "resultCount": resp.results.len(),
                "redactions": redactions_count,
                "truncated": truncated_flag,
            })),
        })
    }
}

pub fn tavily_error_to_tool_error(e: TavilyError, locale: Locale) -> ToolError {
    ToolError::Execution(e.model_message(locale))
}

pub(crate) fn truncate_with_notice(text: &str, max: usize, notice: &str, locale: Locale) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let notice_with_marker = format!("\n\n{}\n\n", notice);
    // budget: how many bytes of original text we can fit before the notice.
    // We need at least 1 byte for valid output; if budget <= 0, the notice
    // itself exceeds max and we just return notice + ellipsis (edge case).
    let budget = max.saturating_sub(notice_with_marker.len() + 1);
    // 「以下省略 N 字符」尾巴按 locale 取文案(zh 逐字节锁定),不含前导 \n。
    let omitted_tail = |n: usize| {
        if locale.is_zh() {
            format!("... (以下省略 {} 字符)", n)
        } else {
            format!("... ({} characters omitted)", n)
        }
    };
    if budget == 0 {
        // Notice is longer than max — return notice only with full-count ellipsis.
        return format!("{}\n{}", notice, omitted_tail(text.len()));
    }
    // Walk backward from budget to the nearest UTF-8 character boundary.
    let mut cut = budget;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!(
        "{}{}\n{}",
        &text[..cut],
        notice_with_marker,
        omitted_tail(text.len() - cut)
    )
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

    use crate::llm::tools::tavily::client::TavilyClient;

    #[test]
    fn truncate_short_text_unchanged() {
        let s = "hello";
        assert_eq!(
            truncate_with_notice(s, 100, "notice", Locale::ZhCn),
            "hello"
        );
    }

    #[test]
    fn truncate_long_text_keeps_notice_zh() {
        let s = "a".repeat(1000);
        let r = truncate_with_notice(&s, 100, "X", Locale::ZhCn);
        assert!(r.contains("X"));
        assert!(r.contains("以下省略"));
        assert!(r.len() < 200);
    }

    #[test]
    fn truncate_long_text_keeps_notice_en() {
        // en 分支:省略尾巴用英文文案。
        let s = "a".repeat(1000);
        let r = truncate_with_notice(&s, 100, "X", Locale::En);
        assert!(r.contains("X"));
        assert!(r.contains("characters omitted"));
        assert!(!r.contains("以下省略"));
        assert!(r.len() < 200);
    }

    #[test]
    fn truncate_at_utf8_boundary() {
        let s = "中".repeat(500); // 3 bytes per char
        let r = truncate_with_notice(&s, 50, "X", Locale::ZhCn);
        // 确保没切碎中文（每个字符要么是 ASCII 要么是中文）
        for ch in r.chars() {
            assert!(
                ch.is_ascii() || ch as u32 > 0x4E00,
                "char {} should be complete",
                ch
            );
        }
    }

    #[test]
    fn truncate_budget_zero_returns_notice_only() {
        // notice 比 max 还长 → budget=0 路径(line 167 false 分支)。
        let r = truncate_with_notice("long text", 5, "VERY_LONG_NOTICE", Locale::ZhCn);
        assert!(r.contains("VERY_LONG_NOTICE"));
        assert!(r.contains("以下省略"));
    }

    #[test]
    fn format_markdown_includes_title_url_content() {
        let results = [super::super::types::SearchResult {
            title: "Title1".into(),
            url: "https://a".into(),
            content: "C1".into(),
            score: 0.9,
            raw_content: None,
        }];
        let mut output = String::new();
        for (i, r) in results.iter().enumerate() {
            output.push_str(&format!(
                "{}. [{}]({})\n   {}\n\n",
                i + 1,
                r.title,
                r.url,
                r.content
            ));
        }
        assert!(output.contains("[Title1](https://a)"));
    }

    #[test]
    fn scrub_strips_tvly_key_in_output() {
        let s = "search result: tvly-abcdef0123456789abcdef01 leaked";
        let level = ScrubLevel::Strict;
        let r = scrub_text(s, level);
        assert!(r.text.contains("[REDACTED:tavily_api_key]"));
    }

    // ─── execute() 路径,带 wiremock 模拟 Tavily HTTP ─────────────────

    async fn make_tool(server: &MockServer, scrub: ScrubLevel) -> TavilySearchTool {
        let client = TavilyClient::with_base_url(server.uri()).unwrap();
        TavilySearchTool {
            api_key: "tvly-test".into(),
            client: Arc::new(client),
            scrub_level: Arc::new(Mutex::new(scrub)),
        }
    }

    #[tokio::test]
    async fn execute_rejects_missing_query() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        let tool = make_tool(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(json!({}), dummy_abort_rx(), Locale::ZhCn)
            .await;
        match r {
            Err(ToolError::InvalidArgs(msg)) => assert!(msg.contains("missing 'query'")),
            other => panic!("expected InvalidArgs missing, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn execute_rejects_empty_query() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        let tool = make_tool(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(json!({"query": ""}), dummy_abort_rx(), Locale::ZhCn)
            .await;
        match r {
            Err(ToolError::InvalidArgs(msg)) => assert!(msg.contains("不能为空")),
            other => panic!("expected InvalidArgs empty, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn execute_rejects_non_string_query() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        let tool = make_tool(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(json!({"query": 42}), dummy_abort_rx(), Locale::ZhCn)
            .await;
        match r {
            Err(ToolError::InvalidArgs(msg)) => assert!(msg.contains("missing 'query'")),
            other => panic!("expected InvalidArgs missing, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn execute_happy_path_renders_results() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "query": "rust",
                "results": [
                    {"title": "Title 1", "url": "https://a", "content": "content A", "score": 0.9},
                    {"title": "Title 2", "url": "https://b", "content": "content B", "score": 0.8}
                ],
                "answer": "summary answer"
            })))
            .mount(&server)
            .await;
        let tool = make_tool(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(json!({"query": "rust"}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .unwrap();
        assert!(r.output.contains("Title 1"));
        assert!(r.output.contains("Title 2"));
        assert!(r.output.contains("summary answer"));
        // metadata 路径
        let meta = r.metadata.expect("metadata present");
        assert_eq!(meta["policyStage"], "tavily_search");
        assert_eq!(meta["resultCount"], 2);
        assert_eq!(meta["truncated"], false);
    }

    #[tokio::test]
    async fn execute_no_results_renders_empty_placeholder() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "query": "x",
                "results": [],
                "answer": null
            })))
            .mount(&server)
            .await;
        let tool = make_tool(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(json!({"query": "x"}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .unwrap();
        assert!(r.output.contains("无结果"));
        assert_eq!(r.metadata.unwrap()["resultCount"], 0);
    }

    #[tokio::test]
    async fn execute_no_answer_only_results() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // answer 为 null 但 results 非空 → 跳过 answer banner 但渲染 result list。
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "query": "x",
                "results": [{"title": "T", "url": "https://x", "content": "C", "score": 0.5}],
                "answer": null
            })))
            .mount(&server)
            .await;
        let tool = make_tool(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(json!({"query": "x"}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .unwrap();
        assert!(!r.output.contains("Tavily 综合回答"));
        assert!(r.output.contains("[T](https://x)"));
    }

    #[tokio::test]
    async fn execute_truncates_long_output() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "query": "x",
                "results": [{
                    "title": "long",
                    "url": "https://x",
                    "content": "a".repeat(40_000),
                    "score": 0.5
                }],
                "answer": null
            })))
            .mount(&server)
            .await;
        let tool = make_tool(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(json!({"query": "x"}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .unwrap();
        assert!(r.output.contains("已截断"));
        assert_eq!(r.metadata.unwrap()["truncated"], true);
    }

    #[tokio::test]
    async fn execute_scrubs_secrets_in_response() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "query": "x",
                "results": [{
                    "title": "leak",
                    "url": "https://x",
                    "content": "AKIAIOSFODNN7EXAMPLE here",
                    "score": 0.5
                }],
                "answer": null
            })))
            .mount(&server)
            .await;
        let tool = make_tool(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(json!({"query": "x"}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .unwrap();
        assert!(!r.output.contains("AKIAIOSFODNN7EXAMPLE"));
    }

    #[tokio::test]
    async fn execute_propagates_invalid_key() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let tool = make_tool(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(json!({"query": "x"}), dummy_abort_rx(), Locale::ZhCn)
            .await;
        assert!(matches!(r, Err(ToolError::Execution(_))));
    }

    #[tokio::test]
    async fn execute_optional_fields_propagate_correctly() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // max_results / topic / time_range / include_domains 都传 → 进 SearchRequest。
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "query": "x",
                "results": [],
                "answer": null
            })))
            .mount(&server)
            .await;
        let tool = make_tool(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(
                json!({
                    "query": "x",
                    "max_results": 7,
                    "topic": "news",
                    "time_range": "week",
                    "include_domains": ["a.com", "b.com"]
                }),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        assert!(r.is_ok());
    }

    // ─── Round-60 (2026-06-29): include_answer + search_depth are exposed
    // to the LLM. The wiremock checks the JSON body the LLM controls
    // (not the response) so we can lock the propagation without
    // depending on Tavily's response shape.

    #[tokio::test]
    async fn execute_propagates_include_answer_true() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // LLM explicitly opts into Tavily's built-in answer field.
        // The wire body must include `"include_answer": true` so
        // Tavily returns the `answer` field in the response.
        use wiremock::matchers::body_partial_json;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .and(body_partial_json(json!({"include_answer": true})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "query": "x",
                "results": [],
                "answer": "Tavily's LLM summary"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let tool = make_tool(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(
                json!({"query": "x", "include_answer": true}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        // Tavily 自己的 answer 应该出现在我们的渲染输出里
        assert!(r.output.contains("Tavily's LLM summary"));
    }

    #[tokio::test]
    async fn execute_defaults_include_answer_to_false() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // 不传 include_answer → 走默认 false → Tavily 不会附带 answer
        // 字段,我们的渲染也跳过 "Tavily 综合回答" banner。
        use wiremock::matchers::body_partial_json;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .and(body_partial_json(json!({"include_answer": false})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "query": "x",
                "results": [{"title": "T", "url": "https://x", "content": "C", "score": 0.5}],
                "answer": null
            })))
            .expect(1)
            .mount(&server)
            .await;
        let tool = make_tool(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(json!({"query": "x"}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .unwrap();
        // 不会出 "Tavily 综合回答" banner,因为 answer 是 null
        assert!(!r.output.contains("Tavily 综合回答"));
    }

    #[tokio::test]
    async fn execute_propagates_search_depth_advanced() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // LLM 切到 advanced depth 时,wire body 必须带
        // `"search_depth": "advanced"`,Tavily 才会做 follow-up 搜索。
        use wiremock::matchers::body_partial_json;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .and(body_partial_json(json!({"search_depth": "advanced"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "query": "x",
                "results": [],
                "answer": null
            })))
            .expect(1)
            .mount(&server)
            .await;
        let tool = make_tool(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(
                json!({"query": "x", "search_depth": "advanced"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        assert!(r.is_ok());
    }

    #[test]
    fn parameters_schema_includes_include_answer_and_search_depth() {
        // 锁 schema 暴露给 LLM 的字段,防止以后从 schema 里删掉
        // (LLM 看不到就永远用不上)。
        let tool_schema = make_tool_sync_schema();
        let props = tool_schema["properties"].as_object().expect("properties");
        assert!(
            props.contains_key("include_answer"),
            "schema must expose include_answer"
        );
        assert!(
            props.contains_key("search_depth"),
            "schema must expose search_depth"
        );
        // 描述里必须点出 "默认关" 以便 LLM 知道不传就是关
        let include_answer_desc = props["include_answer"]["description"]
            .as_str()
            .expect("include_answer.description");
        assert!(
            include_answer_desc.contains("默认关") || include_answer_desc.contains("默认"),
            "include_answer description must say it's off by default: {include_answer_desc}"
        );
    }

    /// Helper for schema tests: make a TavilySearchTool with a dummy
    /// HTTP client + scrub level, only to read the schema.
    fn make_tool_sync_schema() -> Value {
        make_tool_sync_schema_for(Locale::ZhCn)
    }

    fn make_tool_sync_schema_for(locale: Locale) -> Value {
        use crate::llm::tools::tavily::client::TavilyClient;
        use std::sync::Arc;
        use tokio::sync::Mutex;
        let tool = TavilySearchTool {
            api_key: "tvly-test".into(),
            client: Arc::new(TavilyClient::new().unwrap()),
            scrub_level: Arc::new(Mutex::new(ScrubLevel::Strict)),
        };
        tool.parameters_schema(locale)
    }

    #[test]
    fn parameters_schema_en_localizes_param_descriptions() {
        // 本地化(R2+R3):trait 的 parameters_schema 带 locale 后,
        // en 回合的 schema 参数文案必须是英文,且字段集合与 zh 一致。
        let zh = make_tool_sync_schema_for(Locale::ZhCn);
        let en = make_tool_sync_schema_for(Locale::En);
        assert_eq!(
            zh["properties"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            en["properties"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            "zh/en schema must expose the same property set"
        );
        assert_eq!(zh["required"], en["required"]);
        let props = en["properties"].as_object().expect("properties");
        let include_answer_desc = props["include_answer"]["description"]
            .as_str()
            .expect("include_answer.description");
        // en 侧同样必须点出默认关
        assert!(
            include_answer_desc.contains("default off"),
            "en include_answer description must say it's off by default: {include_answer_desc}"
        );
        assert!(props["query"]["description"]
            .as_str()
            .unwrap()
            .contains("Search keywords"));
    }

    // ── Round-117 Task 5: tavily_search description must limit to explicit/time-sensitive ──

    #[test]
    fn tavily_search_description_limits_to_explicit_or_time_sensitive() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // Round-117 Task 5 §Step 4: tavily_search.description() must
        // explicitly tell the model to call this tool ONLY when the user
        // explicitly requests web search OR asks a time-sensitive question
        // beyond training data. It must NOT be used for stable how-to
        // (DIRECT path) or live machine state (LOCAL path).
        let tool = TavilySearchTool {
            api_key: "tvly-test".into(),
            client: Arc::new(TavilyClient::new().unwrap()),
            scrub_level: Arc::new(Mutex::new(ScrubLevel::Strict)),
        };
        let desc = tool.description(Locale::ZhCn);
        assert!(
            desc.contains("明确要求联网搜索") || desc.contains("强时效"),
            "tavily_search.description() must state the explicit-search or \
             time-sensitive restriction. Current description: {desc}"
        );
        assert!(
            desc.contains("不要用来回答本机状态类问题"),
            "tavily_search.description() must explicitly tell the model NOT to \
             call it for local-machine state. Current description: {desc}"
        );
    }

    #[test]
    fn tavily_search_description_warns_against_default_search_in_follow_up() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // User-reported regression: after an explicit search in turn 1, the
        // model keeps calling tavily_search on turn 2 even when the user asks
        // a simple general-knowledge question. The description must tell the
        // model to re-evaluate each turn independently and not default to
        // search just because the previous turn used it.
        let tool = TavilySearchTool {
            api_key: "tvly-test".into(),
            client: Arc::new(TavilyClient::new().unwrap()),
            scrub_level: Arc::new(Mutex::new(ScrubLevel::Strict)),
        };
        let desc = tool.description(Locale::ZhCn);
        assert!(
            desc.contains("不要") && (desc.contains("连续对话") || desc.contains("上一轮")),
            "tavily_search.description() must warn the model NOT to default to \
             search in follow-up turns. Current description: {desc}"
        );
    }

    // ─── 本地化(R2+R3):description 与 execute 输出按 locale 出中/英 ───

    #[test]
    fn tavily_search_description_golden_both_locales() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // GOLDEN_ZH/GOLDEN_EN 整句锁定(先例:agent_binding.rs)。
        // zh 逐字节不动(上游 Round-117 测试依赖其中的中文字面量)。
        const GOLDEN_ZH: &str = "联网搜索 Tavily。输入关键词返回 Top N 条结果（标题 + URL + 摘要）。**只在以下情况调用**:1. 用户**明确要求联网搜索**;2. 问题是**训练数据截止之后的强时效事实**(e.g. 现在 AAPL 股价 / 今天天气 / 最新 release 版本);3. 用户给了主题描述、目的是要**直接拿到一个或多个外部链接**(e.g. 用户说\"找一下 X 的官网\" / \"X 的 GitHub repo\" / \"X 的 release notes\") —— 不要用本工具找\"Python 教程 / OAuth 入门文章\"这类稳定概念资料。**不要因为是连续对话或上一轮调用过本工具就默认搜索；每一轮都要独立判断当前消息是否需要搜索**。**不要用来回答本机状态类问题**(当前目录 / 已装软件版本 / 当前 shell)—— 这些走 LOCAL 路径用 probe_env / run_shell。**也不要查稳定 how-to**(如何安装 gh / 怎么配 ssh)—— 直接回答。典型工作流：如果确定要搜索，先用本工具搜索,**snippet 已能回答时立即停止**,如需精读某条结果再用 tavily_extract 抓全文。单次结果上限 32KB。";
        const GOLDEN_EN: &str = "Web search via Tavily. Given keywords, returns the top N results (title + URL + snippet). **Only call this when**: 1. the user **explicitly asks for a web search**; 2. the question is about **strongly time-sensitive facts past your training cutoff** (e.g. current AAPL stock price / today's weather / latest release version); 3. the user describes a topic and wants **one or more external links directly** (e.g. \"find the official site of X\" / \"X's GitHub repo\" / \"X's release notes\") — do NOT use this tool to find stable conceptual material like \"Python tutorials / OAuth intro articles\". **Do not default to searching just because the conversation is ongoing or a previous turn used this tool; re-evaluate each message independently**. **Do not use it for local machine state questions** (current directory / installed software versions / current shell) — those go through the LOCAL path with probe_env / run_shell. **Also do not look up stable how-tos** (how to install gh / how to configure ssh) — answer directly. Typical workflow: if a search is warranted, search with this tool first, **stop as soon as the snippets answer the question**, and only use tavily_extract to fetch the full text of a specific result when deeper reading is needed. Single-call result cap: 32KB.";
        let tool = TavilySearchTool {
            api_key: "tvly-test".into(),
            client: Arc::new(TavilyClient::new().unwrap()),
            scrub_level: Arc::new(Mutex::new(ScrubLevel::Strict)),
        };
        assert_eq!(tool.description(Locale::ZhCn), GOLDEN_ZH);
        assert_eq!(tool.description(Locale::En), GOLDEN_EN);
    }

    #[tokio::test]
    async fn execute_rejects_empty_query_en() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        let tool = make_tool(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(json!({"query": ""}), dummy_abort_rx(), Locale::En)
            .await;
        match r {
            Err(ToolError::InvalidArgs(msg)) => assert!(msg.contains("must not be empty")),
            other => panic!("expected InvalidArgs empty, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn execute_en_renders_answer_header_and_no_results_placeholder() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // en 回合:answer banner 用英文 header;空结果用英文占位。
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "query": "x",
                "results": [],
                "answer": null
            })))
            .mount(&server)
            .await;
        let tool = make_tool(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(json!({"query": "x"}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap();
        assert!(r.output.contains("(no results)"));
        assert!(!r.output.contains("无结果"));
    }

    #[tokio::test]
    async fn execute_en_renders_answer_banner() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "query": "x",
                "results": [{"title": "T", "url": "https://x", "content": "C", "score": 0.5}],
                "answer": "summary answer"
            })))
            .mount(&server)
            .await;
        let tool = make_tool(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(json!({"query": "x"}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap();
        assert!(r.output.contains("**Tavily answer**: summary answer"));
        assert!(!r.output.contains("综合回答"));
    }

    #[tokio::test]
    async fn execute_en_truncates_with_english_notice() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "query": "x",
                "results": [{
                    "title": "long",
                    "url": "https://x",
                    "content": "a".repeat(40_000),
                    "score": 0.5
                }],
                "answer": null
            })))
            .mount(&server)
            .await;
        let tool = make_tool(&server, ScrubLevel::Strict).await;
        let r = tool
            .execute(json!({"query": "x"}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap();
        assert!(r.output.contains("[Results truncated to 32KB"));
        assert!(r.output.contains("characters omitted"));
        assert_eq!(r.metadata.unwrap()["truncated"], true);
    }

    // ─── review R2 W3(2026-08-31):abort 行为(fast-path + 退避中 ⏹)─────

    #[tokio::test]
    async fn execute_returns_aborted_immediately_when_abort_already_signaled() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // fast-path:abort 已按下 → 不进 HTTP(服务器收不到任何请求),
        // 立即 ToolError::Aborted(与 run_shell 的同款约定对齐)。
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "query": "x", "results": [], "answer": null
            })))
            .mount(&server)
            .await;
        let tool = make_tool(&server, ScrubLevel::Strict).await;
        let (tx, rx) = tokio::sync::watch::channel(true);
        drop(tx);
        let r = tool.execute(json!({"query": "x"}), rx, Locale::ZhCn).await;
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
    async fn execute_abort_during_429_backoff_settles_immediately() {
        let _proxy_guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        // 持续 429 + retry-after 5s → 首个请求后进入 5s 退避;退避期间按
        // ⏹ 必须立即落定 Aborted,且退避 sleep 被 drop、重试请求不再发出
        // (服务器最终只收到 1 个请求)。真实时钟但全程远小于 5s ——
        // 若退避不挂 abort,本测试会挂满 5s 并以 RateLimited 收场。
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "5"))
            .mount(&server)
            .await;
        let tool = make_tool(&server, ScrubLevel::Strict).await;
        let (abort_tx, abort_rx) = tokio::sync::watch::channel(false);
        let handle = tokio::spawn(async move {
            tool.execute(json!({"query": "x"}), abort_rx, Locale::ZhCn)
                .await
        });
        // 等首个请求到达服务器(此刻客户端已进入 5s 退避 sleep)。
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
        let start = std::time::Instant::now();
        abort_tx.send(true).unwrap();
        let r = handle.await.unwrap();
        assert!(
            matches!(r, Err(ToolError::Aborted)),
            "expected Aborted, got {r:?}"
        );
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "abort during 5s backoff must settle fast, took {:?}",
            start.elapsed()
        );
        // 给 runtime 一个窗口确认退避被 drop:重试请求不会发出。
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            1,
            "backoff sleep must be cancelled on abort — no retry request"
        );
    }
}
