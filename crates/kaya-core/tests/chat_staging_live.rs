//! `/chat` R6 上下文解锁实测(2026-09-30)。
//!
//! 服务端 R6 已在测试环境将 per-msg 上限提到 4 MiB、total 提到 4 MiB
//! (旧值 32768 / 262144);客户端配套把 `MAX_MESSAGE_BYTES` 提到 1 MiB、
//! `MAX_TOTAL_BYTES` 提到 4 MiB。本文件用显式配置的**真实目标端点**验证三条场景。
//!
//! 默认全部跳过 —— 置 `KAYA_STAGING_CHAT_LIVE=1` 且提供 `KAYA_STAGING_BASE_URL`
//! 与 `KAYA_STAGING_ACCESS_TOKEN` 才执行(对齐 `agent_cli_live.rs` 的
//! `KAYA_LIVE_AGENT_TESTS` 惯例):
//!
//! ```sh
//! KAYA_STAGING_CHAT_LIVE=1 \
//! KAYA_STAGING_BASE_URL="https://<your-staging-host>" \
//! KAYA_STAGING_ACCESS_TOKEN="<access_token>" \
//! cargo test -p kaya-core --test chat_staging_live -- --nocapture --test-threads=1
//! ```
//!
//! 三个场景:
//!   1. `single_tool_result_over_32kib_not_truncated` — 单条 tool 结果
//!      ~100 KiB(旧 per-msg 32768 必截尾),尾部埋 marker,断言模型能引用
//!      完整内容(200 且回答含尾部 marker)。
//!   2. `history_over_256kib_no_total_trim` — 19 条消息总量 ~342 KB(旧
//!      total 262144 必丢最老),最老消息埋口令,断言 200 且模型答得出口令。
//!   3. `over_4mib_trims_oldest_proxy_accepts` — 总量 ~5.7 MiB,客户端
//!      `trim_for_proxy` 裁到 ≤4 MiB 后发送;代理层必须接受 —— 400/413
//!      尺寸拒绝 = 失败。4 MiB 文本超出 1M token 模型上下文,上游
//!      `context_length_exceeded`(502 rejected by upstream)也算通过:
//!      它证明拒绝来自模型而非代理层(边界行为不变,仅阈值上移)。
//!
//! 注意:真实消耗目标环境配额(场景 2 约 25 万 prompt tokens,场景 3 约
//! 4 MiB 上传);模型为服务端默认(model 字段缺省 = 跟随默认)。

use futures::StreamExt;
use kaya_core::llm::client::{ChatRequest, LLMClient, LlmError};
use kaya_core::llm::types::{Message, Role, StreamEvent, ToolCall, ToolCallStatus};
use kaya_core::llm::yunhou_chat::YunhouChatProvider;
use std::time::Duration;

const LIVE_FLAG: &str = "KAYA_STAGING_CHAT_LIVE";
const TOKEN_ENV: &str = "KAYA_STAGING_ACCESS_TOKEN";
const BASE_URL_ENV: &str = "KAYA_STAGING_BASE_URL";

#[derive(Debug, Clone, PartialEq, Eq)]
struct LiveCfg {
    base_url: String,
    access_token: String,
}

fn parse_live_cfg(
    live_flag: bool,
    token: Option<String>,
    base_url: Option<String>,
) -> Result<Option<LiveCfg>, String> {
    if !live_flag {
        return Ok(None);
    }
    let access_token = token
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("{LIVE_FLAG} 已置位但缺少非空的 {TOKEN_ENV}"))?;
    let base_url = base_url
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("{LIVE_FLAG} 已置位但缺少非空的 {BASE_URL_ENV}"))?;
    Ok(Some(LiveCfg {
        base_url,
        access_token,
    }))
}

fn live_cfg() -> Option<LiveCfg> {
    parse_live_cfg(
        std::env::var_os(LIVE_FLAG).is_some(),
        std::env::var(TOKEN_ENV).ok(),
        std::env::var(BASE_URL_ENV).ok(),
    )
    .unwrap_or_else(|e| panic!("{e}"))
}

fn msg(role: Role, content: String) -> Message {
    Message {
        turn_identity: None,
        images: vec![],
        id: format!("m_{}", uuid::Uuid::new_v4().simple()),
        role,
        content,
        reasoning: None,
        tool_calls: None,
        tool_call_id: None,
        created_at: chrono::Utc::now().timestamp(),
    }
}

/// 确定性填充文本:总行数循环,长度近似 `approx_bytes`(ASCII,1 byte/char)。
fn filler(tag: &str, approx_bytes: usize) -> String {
    let line =
        format!("{tag} log line: worker heartbeat ok, no errors, payload checksum a1b2c3d4e5f6\n");
    let mut out = String::with_capacity(approx_bytes + line.len());
    while out.len() < approx_bytes {
        out.push_str(&line);
    }
    out
}

/// 消费整条流:拼接 TextDelta,Err item 直接上抛。返回 (全文, 是否收到 Finish)。
async fn collect_text(
    stream: std::pin::Pin<Box<dyn futures::Stream<Item = Result<StreamEvent, LlmError>> + Send>>,
) -> Result<(String, bool), LlmError> {
    let mut text = String::new();
    let mut finished = false;
    let mut stream = stream;
    while let Some(item) = stream.next().await {
        match item? {
            StreamEvent::TextDelta { delta, .. } => text.push_str(&delta),
            StreamEvent::Finish { .. } => finished = true,
            _ => {}
        }
    }
    Ok((text, finished))
}

fn ensure_direct_proxy() {
    static INIT_DIRECT: std::sync::Once = std::sync::Once::new();
    INIT_DIRECT.call_once(kaya_core::net::proxy::install_direct_for_cli);
}

async fn run_request(
    cfg: &LiveCfg,
    messages: Vec<Message>,
    timeout: Duration,
) -> Result<String, LlmError> {
    // 集成测试二进制不像 Tauri / kaya-cli 那样初始化代理运行时;仅首次显式直连。
    ensure_direct_proxy();
    let provider = YunhouChatProvider::new(cfg.base_url.clone(), cfg.access_token.clone());
    let (_abort_tx, abort_rx) = tokio::sync::watch::channel(false);
    let request = ChatRequest {
        model: String::new(), // provider 用自身 model 字段(None = 跟随默认)
        messages,
        tools: vec![],
        reasoning_model: None,
        thinking_enabled: false,
    };
    let stream = tokio::time::timeout(timeout, provider.stream_chat(request, abort_rx))
        .await
        .map_err(|_| LlmError::Network("stream_chat handshake timeout".into()))??;
    let (text, finished) = tokio::time::timeout(timeout, collect_text(stream))
        .await
        .map_err(|_| LlmError::Network("stream collect timeout".into()))??;
    assert!(finished, "流未收到 Finish 就结束了");
    Ok(text)
}

#[test]
fn parse_live_cfg_enforces_required_env_vars() {
    assert_eq!(parse_live_cfg(false, None, None), Ok(None));
    assert_eq!(
        parse_live_cfg(
            false,
            Some("tok".into()),
            Some("https://example.test".into())
        ),
        Ok(None)
    );
    assert!(
        parse_live_cfg(true, None, Some("https://example.test".into()))
            .unwrap_err()
            .contains(TOKEN_ENV)
    );
    assert!(parse_live_cfg(
        true,
        Some("   ".into()),
        Some("https://example.test".into())
    )
    .unwrap_err()
    .contains(TOKEN_ENV));
    assert!(parse_live_cfg(true, Some("tok".into()), None)
        .unwrap_err()
        .contains(BASE_URL_ENV));
    assert!(parse_live_cfg(true, Some("tok".into()), Some("  ".into()))
        .unwrap_err()
        .contains(BASE_URL_ENV));
    assert_eq!(
        parse_live_cfg(
            true,
            Some("  tok-1  ".into()),
            Some("  https://staging.example.test  ".into())
        ),
        Ok(Some(LiveCfg {
            base_url: "https://staging.example.test".into(),
            access_token: "tok-1".into(),
        }))
    );
}

// ─── 场景 1:单条 > 32 KiB 工具结果不截断 ────────────────────────────────────

#[tokio::test]
async fn single_tool_result_over_32kib_not_truncated() {
    let Some(cfg) = live_cfg() else {
        eprintln!("skip: 未置 {LIVE_FLAG}");
        return;
    };
    const TAIL_MARKER: &str = "TAIL-MARKER-9F3X7Q-R6";
    // 100 KiB:旧 per-msg 32768 下尾部 marker 必然被截掉;新 1 MiB 下完整送达。
    let mut tool_content = filler("s1", 100 * 1024);
    tool_content.push_str(TAIL_MARKER);
    tool_content.push('\n');

    let mut assistant = msg(Role::Assistant, String::new());
    assistant.tool_calls = Some(vec![ToolCall {
        id: "call_s1_read".into(),
        name: "run_shell".into(),
        args: serde_json::json!({"command": "cat /tmp/big.log"}),
        status: ToolCallStatus::Done,
        output: None,
        output_full: None,
        output_truncated: None,
        redactions: None,
        error: None,
        started_at: 0,
        finished_at: None,
    }]);
    let mut tool = msg(Role::Tool, tool_content);
    tool.tool_call_id = Some("call_s1_read".into());

    let messages = vec![
        msg(Role::User, "我要运行一个命令,输出稍后给你。".into()),
        assistant,
        tool,
        msg(
            Role::User,
            "上面工具输出的最后一行是什么?请只输出该行的完整内容,不要加任何解释。".into(),
        ),
    ];
    let text = run_request(&cfg, messages, Duration::from_secs(180))
        .await
        .expect("场景 1 请求失败");
    println!(
        "场景 1 模型回答: {}",
        text.chars().take(200).collect::<String>()
    );
    assert!(
        text.contains(TAIL_MARKER),
        "模型未能引用 100 KiB 工具结果的尾部 marker —— 单条消息仍被截断?回答全文: {text}"
    );
}

// ─── 场景 2:总量 > 256 KiB 历史不触发总量裁剪 ──────────────────────────────

#[tokio::test]
async fn history_over_256kib_no_total_trim() {
    let Some(cfg) = live_cfg() else {
        eprintln!("skip: 未置 {LIVE_FLAG}");
        return;
    };
    const SECRET: &str = "BLUE-FALCON-731";
    // 9 对 user/assistant,每条约 19 KB → 总量 ~342 KB:旧 total 262144 下
    // 最老消息(口令所在)必被 trim_for_proxy 丢掉;新 4 MiB 下全量保留。
    // 19 条 ≤ 服务端 ChatMaxMessages=20。
    let mut messages = Vec::new();
    for i in 0..9 {
        let mut user_text = String::new();
        if i == 0 {
            user_text.push_str(&format!("秘密口令:{SECRET}。请记住它,之后我会考你。\n"));
        }
        user_text.push_str(&filler(&format!("s2-u{i}"), 19 * 1024));
        messages.push(msg(Role::User, user_text));
        messages.push(msg(Role::Assistant, filler(&format!("s2-a{i}"), 19 * 1024)));
    }
    messages.push(msg(
        Role::User,
        "我最开始告诉你的秘密口令是什么?请只回答口令本身。".into(),
    ));
    assert!(messages.len() <= 20);

    let text = run_request(&cfg, messages, Duration::from_secs(600))
        .await
        .expect("场景 2 请求失败");
    println!(
        "场景 2 模型回答: {}",
        text.chars().take(200).collect::<String>()
    );
    assert!(
        text.contains(SECRET),
        "模型答不出最老消息里的口令 —— 总量裁剪仍在 256 KiB 触发?回答全文: {text}"
    );
}

// ─── 场景 3:> 4 MiB 时按新预算丢最老,代理层必须接受 ────────────────────────

#[tokio::test]
async fn over_4mib_trims_oldest_proxy_accepts() {
    let Some(cfg) = live_cfg() else {
        eprintln!("skip: 未置 {LIVE_FLAG}");
        return;
    };
    // 19 条 × 300 KB ≈ 5.7 MiB:每条 ≤ 1 MiB 新 per-msg 上限(不被单条截断),
    // 总量超 4 MiB → trim_for_proxy 从最老非 system 丢到 ≤ 4 MiB 再发送。
    let mut messages = Vec::new();
    for i in 0..9 {
        messages.push(msg(Role::User, filler(&format!("s3-u{i}"), 300 * 1024)));
        messages.push(msg(
            Role::Assistant,
            filler(&format!("s3-a{i}"), 300 * 1024),
        ));
    }
    messages.push(msg(Role::User, "以上只是日志填充,回复 ok 即可。".into()));
    assert!(messages.len() <= 20);

    ensure_direct_proxy();
    let provider = YunhouChatProvider::new(cfg.base_url, cfg.access_token);
    let (_abort_tx, abort_rx) = tokio::sync::watch::channel(false);
    let request = ChatRequest {
        model: String::new(),
        messages,
        tools: vec![],
        reasoning_model: None,
        thinking_enabled: false,
    };
    let outcome = tokio::time::timeout(
        Duration::from_secs(600),
        provider.stream_chat(request, abort_rx),
    )
    .await
    .expect("场景 3 stream_chat 超时");

    match outcome {
        Ok(stream) => {
            // 代理层接受且上游也接受(4 MiB 未超模型上下文时)。流内 Err
            // 与握手 Err 同口径分类。
            match collect_text(stream).await {
                Ok((text, finished)) => {
                    println!(
                        "场景 3:200 SSE 完整应答(finish={finished}): {}",
                        text.chars().take(80).collect::<String>()
                    );
                }
                Err(e) => assert_proxy_accepted(e),
            }
        }
        Err(e) => assert_proxy_accepted(e),
    }
}

/// 场景 3 的通过口径:任何错误都允许,**除了**代理层尺寸拒绝(400
/// 「message content too long」/ 413)。上游 context_length_exceeded(502
/// rejected by upstream)证明请求穿过代理到达模型 —— 代理层 4 MiB 已解锁。
fn assert_proxy_accepted(e: LlmError) {
    let text = e.to_string();
    println!("场景 3 错误(分类): {text}");
    if let LlmError::Http { status, .. } = &e {
        assert!(
            !matches!(status, 400 | 413),
            "代理层尺寸拒绝({status})—— R6 解锁未生效?{text}"
        );
    }
    assert!(
        !text.contains("message content too long") && !text.contains("too large"),
        "代理层尺寸拒绝 —— R6 解锁未生效?{text}"
    );
}
