//! 回答语言判定(轻量,无外部语言识别依赖)。
//!
//! AGENTS 当前事实:「回答语言按最新真实用户消息,明确语言要求优先;
//! 无法判断时沿用 locale 默认。工具、文档与历史助手回复不决定回答语言,
//! 内部续写提示必须保持该语言语义。」
//!
//! 2026-11-04(#172):内部续写提示此前按 **UI locale** 选中文或英文 ——
//! 中文界面 + 英文提问时,续写提示本身会把回答带偏成中文。本模块给出
//! 轻量判定:明确语言要求优先,否则按最新真实用户消息的文字。
//!
//! 2026-11-04(#172 复审):判定对象是**完整用户正文**,不是最后一段 ——
//! 「中文问句 + 空行 + 英文代码块」曾被切成英文。三个要素:
//!
//! 1. 剥离壳层注入的机器前缀(协调通知 / 协调上下文 / 绑定前缀 / 态势块 /
//!    换绑便签):它们由壳层渲染,不是用户写的,按 AGENTS 不决定回答语言。
//!    标记与顺序取自真实实现(见 [`strip_injected_prefixes`])。
//! 2. 剥离围栏代码块:代码里的语言是数据,不是用户的语言。围栏口径按
//!    CommonMark,与前端 `src/lib/markdownBlocks.ts` 同口径(见
//!    [`strip_code_blocks`])。
//! 3. 明确语言要求优先;判定不出返回 None,由调用方沿用 locale 默认。

use crate::coordination::context::COORDINATION_CONTEXT_HEADER;
use crate::llm::agent_binding::{target_prefix_marker, target_switched_note_marker};
use crate::llm::agent_situation::{
    LOCAL_AGY_SITUATION_HEADER_EN, LOCAL_AGY_SITUATION_HEADER_ZH, SITUATION_HEADER_EN,
    SITUATION_HEADER_ZH,
};
use crate::llm::locale::Locale;
use crate::llm::types::{Message, Role};

/// 回路自己注入的内部控制消息 id 前缀。
///
/// 这些消息的 role 也是 user,但它们不是「真实用户消息」:上一轮的续写
/// 提示 / must_reply 纠偏若被当成最新用户消息,回答语言就会被内部控制
/// 文本带偏(续写提示的措辞又恰好是「回答语言」的指令)。
const INTERNAL_CONTROL_ID_PREFIXES: [&str; 2] = ["m_continue_", "m_mustreply_"];

/// 明确语言要求(中文回复)。只认窄口径的「回复语言」表述。
const EXPLICIT_ZH_MARKERS: [&str; 5] = ["用中文", "中文回答", "中文回复", "中文作答", "以中文"];

/// 明确语言要求(英文回复)。只认窄口径的「回复语言」表述。
const EXPLICIT_EN_MARKERS: [&str; 5] = ["用英文", "英文回答", "英文回复", "英文作答", "以英文"];

/// 明确语言要求(中文回复,ASCII 写法)。
const EXPLICIT_ZH_ASCII_MARKERS: [&str; 4] = [
    "in chinese",
    "answer in chinese",
    "reply in chinese",
    "respond in chinese",
];

/// 明确语言要求(英文回复,ASCII 写法)。
const EXPLICIT_EN_ASCII_MARKERS: [&str; 4] = [
    "in english",
    "answer in english",
    "reply in english",
    "respond in english",
];

/// 文本里的 CJK 汉字(用于「这段文字是中文」的判定)。
fn contains_cjk(text: &str) -> bool {
    text.chars()
        .any(|char| ('\u{4e00}'..='\u{9fff}').contains(&char))
}

/// 文本里是否有拉丁字母(用于「这段文字是英文」的判定)。
fn contains_latin_letters(text: &str) -> bool {
    text.chars().any(|char| char.is_ascii_alphabetic())
}

/// 明确语言要求(回复语言);没有明确要求时返回 None。
///
/// 命中优先于文字判定(AGENTS:明确语言要求优先)。判定范围是用户正文:
/// 用户的明确要求可能出现在任何一段。
fn explicit_language_request(text: &str) -> Option<Locale> {
    let lower = text.to_ascii_lowercase();
    for marker in EXPLICIT_ZH_MARKERS {
        if text.contains(marker) {
            return Some(Locale::ZhCn);
        }
    }
    for marker in EXPLICIT_EN_MARKERS {
        if text.contains(marker) {
            return Some(Locale::En);
        }
    }
    for marker in EXPLICIT_ZH_ASCII_MARKERS {
        if lower.contains(marker) {
            return Some(Locale::ZhCn);
        }
    }
    for marker in EXPLICIT_EN_ASCII_MARKERS {
        if lower.contains(marker) {
            return Some(Locale::En);
        }
    }
    None
}

/// 壳层注入的机器前缀标记(单一来源,不另抄)。
///
/// 拼接顺序(`llm_chat`):**协调路由通知 → 协调上下文 → 态势块 → 绑定前缀
/// → 换绑便签 → 用户正文**。段落标记取自渲染方本身:
/// - 协调上下文首行:`coordination::context::COORDINATION_CONTEXT_HEADER`;
/// - 态势块首行:`agent_situation::SITUATION_HEADER_*`;
/// - 绑定前缀起始:`agent_binding::target_prefix_marker`(构建期内嵌模板
///   首个占位符之前的固定文本);
/// - 换绑便签起始:`agent_binding::target_switched_note_marker`(同口径,
///   2026-11-11,#172 终审 —— 便签此前没有生产者标记,换绑后的首条跨语言
///   消息会把回答语言带偏)。
fn injected_prefix_markers() -> [&'static str; 9] {
    [
        COORDINATION_CONTEXT_HEADER,
        SITUATION_HEADER_ZH,
        SITUATION_HEADER_EN,
        LOCAL_AGY_SITUATION_HEADER_ZH,
        LOCAL_AGY_SITUATION_HEADER_EN,
        target_prefix_marker(Locale::ZhCn),
        target_prefix_marker(Locale::En),
        target_switched_note_marker(Locale::ZhCn),
        target_switched_note_marker(Locale::En),
    ]
}

/// `llm_commands` 注入的 owner / handback 单行路由通知。
const COORDINATION_ROUTE_NOTICE_PREFIXES: [&str; 2] = [
    "[coordination: owner work_item_id=",
    "[coordination: handback=",
];

/// 路由通知只占一行,下一段可能直接是用户正文,不能按空行剥离。
fn strip_leading_coordination_route_notice(text: &str) -> Option<&str> {
    let trimmed = text.trim_start();
    let (notice, rest) = trimmed.split_once('\n')?;
    (notice.ends_with(']')
        && COORDINATION_ROUTE_NOTICE_PREFIXES
            .iter()
            .any(|marker| notice.starts_with(marker)))
    .then_some(rest)
}

/// 去掉以机器标记开头的**首段**(到下一个空行为止);未命中返回 None。
///
/// 段落式注入块都不含空行:绑定前缀是单段;态势块的每个字段都是单行(摘要
/// 是「 / 」拼接的屏幕尾部);协调上下文是单行 JSON,所以「到下一个空行
/// 为止」就是块的边界。
fn strip_leading_injected_paragraph(text: &str) -> Option<&str> {
    let trimmed = text.trim_start();
    if !injected_prefix_markers()
        .iter()
        .any(|marker| trimmed.starts_with(marker))
    {
        return None;
    }
    Some(match trimmed.find("\n\n") {
        Some(at) => &trimmed[at + 2..],
        None => "",
    })
}

/// 剥离壳层注入的机器前缀(路由通知 / 协调上下文 / 态势块 / 绑定前缀),只留用户正文。
///
/// 只按**已知标记**剥离,不按「最后一个空行」猜 —— 用户正文自己可以含
/// 空行(多段正文),按空行猜会把用户正文切错(2026-11-04 复审)。
pub fn strip_injected_prefixes(text: &str) -> &str {
    let mut rest = text;
    while let Some(stripped) = strip_leading_coordination_route_notice(rest)
        .or_else(|| strip_leading_injected_paragraph(rest))
    {
        rest = stripped;
    }
    rest.trim_start()
}

/// 围栏代码块的围栏字符(CommonMark:` 或 ~)。
const FENCE_CHARS: [char; 2] = ['`', '~'];

/// 解析一行的围栏标记:行首 ≤3 个空格 + ≥3 个同种围栏字符。
///
/// 返回 `(围栏字符, 围栏长度, 标记之后的剩余文本)`。口径与前端
/// `src/lib/markdownBlocks.ts` 的 `FENCE_RE`(`/^ {0,3}(`{3,}|~{3,})/`)
/// 一致 —— 两侧同源,避免「前端认围栏、后端不认」把代码正文算进回答
/// 语言判定。
fn parse_fence(line: &str) -> Option<(char, usize, &str)> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let rest = &line[indent..];
    let ch = rest.chars().next()?;
    if !FENCE_CHARS.contains(&ch) {
        return None;
    }
    let len = rest.chars().take_while(|c| *c == ch).count();
    if len < 3 {
        return None;
    }
    // 围栏字符是 ASCII,字节数 == 字符数。
    Some((ch, len, &rest[len..]))
}

/// 去掉围栏代码块(``` / ~~~ 包裹的整段)。
///
/// 代码里的语言是数据,不能决定回答语言。围栏口径按 CommonMark
/// (与 `src/lib/markdownBlocks.ts` 同口径,2026-11-11,#172 终审):
/// - 开启:行首 ≤3 空格 + ≥3 个同种围栏字符;
/// - 闭合:同字符、长度 ≥ 开启长度、其后只允许空白;
/// - 未闭合:吃到文末。
///
/// 旧实现(无脑 `trim_start` + 只比前缀)会把 4 空格缩进的 ``` 当围栏、
/// 用 3 反引号闭合 4 反引号围栏、把 ``` trailing 当闭合 —— 粗筛多剥
/// 用户正文。
fn strip_code_blocks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    // 当前围栏:(围栏字符, 开启长度);None = 不在围栏内。
    let mut fence: Option<(char, usize)> = None;
    for line in text.split_inclusive('\n') {
        let content = line.strip_suffix('\n').unwrap_or(line);
        match fence {
            None => match parse_fence(content) {
                Some((ch, len, _)) => fence = Some((ch, len)),
                None => out.push_str(line),
            },
            Some((ch, open_len)) => {
                if let Some((close_ch, close_len, rest)) = parse_fence(content) {
                    // 闭合围栏:同字符 + 长度不短于开启 + 其后只有空白。
                    if close_ch == ch && close_len >= open_len && rest.trim().is_empty() {
                        fence = None;
                    }
                }
            }
        }
    }
    out
}

/// 判定一段用户文本的回答语言;判定不出返回 None(调用方沿用 locale 默认)。
pub fn detect_reply_language(text: &str) -> Option<Locale> {
    let user_text = strip_injected_prefixes(text);
    let prose = strip_code_blocks(user_text);
    if let Some(locale) = explicit_language_request(&prose) {
        return Some(locale);
    }
    if contains_cjk(&prose) {
        Some(Locale::ZhCn)
    } else if contains_latin_letters(&prose) {
        Some(Locale::En)
    } else {
        None
    }
}

/// 最新真实用户消息的回答语言;没有真实用户消息或判定不出时返回 None。
///
/// 「真实」= 不是回路自己注入的内部控制消息(续写 / must_reply 纠偏)。
pub fn latest_real_user_language(messages: &[Message]) -> Option<Locale> {
    messages
        .iter()
        .rev()
        .find(|message| message.role == Role::User && !is_internal_control(message))
        .and_then(|message| detect_reply_language(&message.content))
}

fn is_internal_control(message: &Message) -> bool {
    INTERNAL_CONTROL_ID_PREFIXES
        .iter()
        .any(|prefix| message.id.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_message(id: &str, content: &str) -> Message {
        Message {
            turn_identity: None,
            images: vec![],
            id: id.into(),
            role: Role::User,
            content: content.into(),
            tool_call_id: None,
            tool_calls: None,
            reasoning: None,
            created_at: 0,
        }
    }

    #[test]
    fn plain_text_language_follows_the_message_script() {
        assert_eq!(
            detect_reply_language("Please explain in English."),
            Some(Locale::En)
        );
        assert_eq!(
            detect_reply_language("请用中文解释这段代码。"),
            Some(Locale::ZhCn)
        );
        assert_eq!(detect_reply_language("1234"), None);
        assert_eq!(detect_reply_language("   "), None);
    }

    #[test]
    fn explicit_language_request_wins_over_the_message_script() {
        assert_eq!(
            detect_reply_language("请用英文回答这个问题"),
            Some(Locale::En)
        );
        assert_eq!(
            detect_reply_language("Please answer in Chinese."),
            Some(Locale::ZhCn)
        );
    }

    /// 多段正文按**整体**判定,不是最后一段(2026-11-04 复审)。
    #[test]
    fn multi_paragraph_body_is_judged_as_a_whole() {
        assert_eq!(
            detect_reply_language("第一段是中文。\n\n第二段还是中文。"),
            Some(Locale::ZhCn)
        );
        assert_eq!(
            detect_reply_language("First paragraph is English.\n\nSecond one too."),
            Some(Locale::En)
        );
        // 末段是英文但整体是中文提问 → 仍是中文。
        assert_eq!(
            detect_reply_language("这段代码为什么报错？\n\nTypeError: x is not a function"),
            Some(Locale::ZhCn)
        );
    }

    /// 代码块不决定语言(2026-11-04 复审):中文问句 + 英文代码块仍是中文。
    #[test]
    fn code_blocks_do_not_decide_the_language() {
        assert_eq!(
            detect_reply_language("这段代码为什么报错？\n\n```js\nconst x = undefined;\n```"),
            Some(Locale::ZhCn)
        );
        assert_eq!(
            detect_reply_language("Why does this fail?\n\n```js\nconst x = undefined;\n```"),
            Some(Locale::En)
        );
        // 只有代码块、没有正文 → 判定不出。
        assert_eq!(
            detect_reply_language("```js\nconst x = undefined;\n```"),
            None
        );
    }

    /// 壳层注入的机器前缀不决定语言:它们按 UI locale 渲染,不是用户写的。
    #[test]
    fn injected_prefix_blocks_do_not_decide_the_language() {
        let situation = "[host] 运行中 agent 态势:\n- codex(tab t1)— 干活 [proj · ~/x]";
        assert_eq!(
            detect_reply_language(&format!("{situation}\n\nPlease explain in English.")),
            Some(Locale::En)
        );
        let binding = "[host 上下文] 本会话已绑定 coding agent Codex(agent_id: codex),在终端 tab「x」(tab_id: t1)。";
        assert_eq!(
            detect_reply_language(&format!("{binding}\n\nPlease explain in English.")),
            Some(Locale::En)
        );
        // 态势块(最外层) + 绑定前缀(其内) + 用户正文,顺序与壳层一致。
        assert_eq!(
            detect_reply_language(&format!(
                "{situation}\n\n{binding}\n\nPlease explain in English."
            )),
            Some(Locale::En)
        );
    }

    /// 换绑便签(第三个机器前缀)不得决定回答语言(2026-11-11,#172 终审)。
    ///
    /// 便签文案与 `public/locales/{zh-CN,en}/chat.json`
    /// `commands.targetSwitchedNote` 逐字一致;Rust 侧从同一份 JSON 构建期
    /// 派生标记(`agent_binding::target_switched_note_marker`),壳层注入的
    /// 三种机器前缀按同一口径剥离。
    #[test]
    fn switched_target_note_does_not_decide_the_language() {
        let note_zh = "[上下文提示] 用户已将目标 agent 从「kimi pane」(Kimi Code)切换到「claude pane」(Claude Code);此前的对话上下文可能属于旧目标,请自行判断相关性。";
        let note_en = "[Context note] The user switched the target agent from \"kimi pane\" (Kimi Code) to \"claude pane\" (Claude Code). Earlier conversation context may belong to the previous target — judge its relevance yourself.";
        // 换绑后的首条消息是英文 → 必须判英文(便签是机器文本,不是用户写的)。
        // 刻意不用「in English」这类显式语言要求句 —— 那会先命中显式口径,
        // 掩盖「便签残留把中文带偏」的真实缺陷。
        assert_eq!(
            detect_reply_language(&format!("{note_zh}\n\nPlease explain this code.")),
            Some(Locale::En)
        );
        assert_eq!(
            detect_reply_language(&format!("{note_en}\n\nPlease explain this code.")),
            Some(Locale::En)
        );
        // 便签 + 多段正文:正文整体中文 → 判中文(便签不参与)。
        assert_eq!(
            detect_reply_language(&format!("{note_zh}\n\n第一段是中文。\n\n第二段还是中文。")),
            Some(Locale::ZhCn)
        );
        // 壳层真实顺序(态势块最外层 → 绑定前缀 → 便签 → 正文)同样只按正文判。
        let situation = "[host] 运行中 agent 态势:\n- codex(tab t1)— 干活 [proj · ~/x]";
        let binding = "[host 上下文] 本会话已绑定 coding agent Codex(agent_id: codex),在终端 tab「x」(tab_id: t1)。";
        assert_eq!(
            detect_reply_language(&format!(
                "{situation}\n\n{binding}\n\n{note_zh}\n\nPlease explain this code."
            )),
            Some(Locale::En)
        );
    }

    /// 围栏口径对齐 `src/lib/markdownBlocks.ts`(2026-11-11,#172 终审)。
    ///
    /// CommonMark 口径:行首 ≤3 空格 + ≥3 个同种围栏字符;闭合围栏必须
    /// 同字符、长度 ≥ 开启长度、其后只允许空白;未闭合吃到文末。
    /// 旧实现(trim_start + 只比前缀)会把 ` ```` ` 围栏用 ``` 闭合、
    /// 把 ``` trailing 当闭合、且把 4 空格缩进的 ``` 当围栏 —— 粗筛多剥
    /// 用户正文。
    #[test]
    fn strip_code_blocks_follows_commonmark_fence_rules() {
        // 基准:成对围栏被整段剥掉。
        assert_eq!(strip_code_blocks("a\n```\ncode\n```\nb"), "a\nb");
        // 闭合长度必须 ≥ 开启长度:4 开启不能用 3 闭合 → 未闭合吃到文末。
        assert_eq!(strip_code_blocks("a\n````\ncode\n```\nb"), "a\n");
        // 3 开启可以用 4 闭合。
        assert_eq!(strip_code_blocks("a\n```\ncode\n````\nb"), "a\nb");
        // 闭合行只允许尾随空白:``` trailing 不是闭合。
        assert_eq!(strip_code_blocks("a\n```\ncode\n``` trailing\nb"), "a\n");
        // 未闭合吃到文末。
        assert_eq!(strip_code_blocks("a\n```\ncode\nb"), "a\n");
        // 混字符不闭合:~ 围栏不能闭合 ` 围栏。
        assert_eq!(strip_code_blocks("a\n```\ncode\n~~~\nb"), "a\n");
        // ≤3 前导空格算围栏,4 空格不算(CommonMark)。
        assert_eq!(strip_code_blocks("a\n   ```\ncode\n   ```\nb"), "a\nb");
        assert_eq!(
            strip_code_blocks("a\n    ```\ncode\n    ```\nb"),
            "a\n    ```\ncode\n    ```\nb"
        );
    }

    /// 跨模块回归:态势块渲染 → 语言判定(2026-11-11,#172 终审)。
    ///
    /// 队列任务标题可能含**空行** —— 旧渲染把它原样写进态势块,把注入块
    /// 撕成两段,第二段残留成「用户正文」参与回答语言判定。修好后态势块
    /// 整块不含空行(`agent_situation::single_line_opt`),reply_language 按
    /// 标记能整段剥掉。
    #[test]
    fn rendered_situation_block_with_multiline_task_does_not_decide_language() {
        use crate::agents::state_registry::AgentRunState;
        use crate::llm::agent_situation::{render_situation, SituationEntry};
        let entry = SituationEntry {
            tab_id: "t1".into(),
            agent_id: "codex".into(),
            state: AgentRunState::Busy,
            excerpt: "干活".into(),
            permission: None,
            context_pct: None,
            minutes_ago: 2,
            todo_pending: 0,
            cwd: None,
            project: None,
            // 任务标题含空行(旧渲染会把注入块撕开)。
            current_task: Some("第一行\n\n第二行".into()),
            options_count: 0,
            generation: None,
            model: None,
            native_summary: None,
            agy_status: None,
            read_only: false,
        };
        let block = render_situation(&[entry], Locale::ZhCn).unwrap();
        assert!(!block.contains("\n\n"), "态势块不得含空行:\n{block}");
        assert_eq!(
            detect_reply_language(&format!("{block}\n\nPlease explain this code.")),
            Some(Locale::En),
            "态势块(哪怕任务标题带空行)不得参与回答语言判定"
        );
    }

    #[test]
    fn coordination_prefixes_do_not_decide_language_or_consume_user_body() {
        let body = "Please explain this.\n\nKeep the second paragraph.";
        let context =
            format!("{COORDINATION_CONTEXT_HEADER}\n{{\"goal_summary\":\"中文工作\"}}\n\n{body}");
        assert_eq!(strip_injected_prefixes(&context), body);
        assert_eq!(detect_reply_language(&context), Some(Locale::En));

        let notices = [
            "[coordination: owner work_item_id=w1; continuation effect_id=e1 is queued within the original approved scope (mode=Append). Delivery is not yet confirmed; do not forward it again or use terminal_write. Scope validation is structural, not a semantic assessment of the instruction.]",
            "[coordination: handback=scope_ambiguous; do not attach this request to the old WorkItem or revive it; clarify scope or propose a new plan]",
        ];
        for notice in notices {
            let routed = format!("{notice}\n{body}");
            assert_eq!(strip_injected_prefixes(&routed), body);
            assert_eq!(detect_reply_language(&routed), Some(Locale::En));

            let combined = format!("{notice}\n{context}");
            assert_eq!(strip_injected_prefixes(&combined), body);
            assert_eq!(detect_reply_language(&combined), Some(Locale::En));
        }
    }

    #[test]
    fn latest_real_user_message_skips_internal_control_messages() {
        let messages = vec![
            user_message("m_user", "请解释这段代码。"),
            user_message("m_mustreply_abc", "[系统续写] ..."),
        ];
        assert_eq!(latest_real_user_language(&messages), Some(Locale::ZhCn));

        let messages = vec![
            user_message("m_user", "Please explain."),
            user_message("m_continue_abc", "[System continuation] ..."),
        ];
        assert_eq!(latest_real_user_language(&messages), Some(Locale::En));
    }

    #[test]
    fn no_real_user_message_yields_none() {
        assert_eq!(latest_real_user_language(&[]), None);
        let assistant = Message {
            turn_identity: None,
            images: vec![],
            id: "m_assistant".into(),
            role: Role::Assistant,
            content: "done".into(),
            tool_call_id: None,
            tool_calls: None,
            reasoning: None,
            created_at: 0,
        };
        assert_eq!(latest_real_user_language(&[assistant]), None);
    }

    #[test]
    fn strip_injected_prefixes_strips_local_agy_situation_headers_without_biasing_language() {
        let zh_header = "[host] 本机只读 AGY 态势:";
        let en_header = "[host] Local read-only AGY status:";
        let en_with_zh_header = format!(
            "{zh_header}\n- antigravity-cli · tab=agy-1 · 已完成 · 只读\n\nPlease summarize status"
        );
        assert_eq!(
            strip_injected_prefixes(&en_with_zh_header),
            "Please summarize status"
        );
        assert_eq!(detect_reply_language(&en_with_zh_header), Some(Locale::En));

        let zh_with_en_header =
            format!("{en_header}\n- antigravity-cli · tab=agy-1 · done · read-only\n\n请总结状态");
        assert_eq!(strip_injected_prefixes(&zh_with_en_header), "请总结状态");
        assert_eq!(
            detect_reply_language(&zh_with_en_header),
            Some(Locale::ZhCn)
        );
    }
}
