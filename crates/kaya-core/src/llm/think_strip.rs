//! `<think>…</think>` 流式剥除器(2026-09-06)。
//!
//! 背景:内置 yunhou 代理上游(DeepSeek 系)与 BYOK Ollama(deepseek-r1 /
//! qwen3 等)会把思考内容以 `<think>…</think>` 标签**内联在 content 正文
//! 通道**输出,而不是走结构化的 reasoning 字段。全链路(provider → agent
//! loop → 前端 / IM sink / CLI / 持久化历史)此前没有任何剥除逻辑,用户
//! 会看到大段英文思考原文,且思考原文随历史喂回下一轮造成自我强化。
//!
//! 剥除单点放在 agent loop 的 TextDelta 入口(见 agent.rs):所有消费端
//! 都在 agent 层之后取文本,单点即可全覆盖。本模块是纯状态机,不依赖
//! async,可独立单测。
//!
//! 语义(前端兜底镜像 `src/lib/thinkStrip.ts` 与之一致):
//! - 完整的 `<think>…</think>` 块(开头或中段、可出现多次)从 text 通道
//!   剥除,块内容进 reasoning 通道(由调用方按 thinking_enabled 决定转投
//!   reasoning 事件还是丢弃)。
//! - 标签可跨 delta 切半:输出尾部若是 `<think>` / `</think>` 的真前缀
//!   (`<`, `<t`, … `</thin`,≤7 字符),滞留待下一 delta 裁决;确认
//!   不是标签前缀时原样放出,一个字符都不丢。
//! - 未闭合的 `<think>` 到流结束:思考内容不进 text(finish 只放出滞留的
//!   "不是标签" 文本)。
//! - 孤立的 `</think>`(无配对开始)按普通文本原样透出,不误吃合法内容。
//! - 只认精确小写标签;UTF-8 安全(扫描只按 `find('<')` 切分,`<` 是
//!   ASCII,所有切片都落在字符边界上,不会切半多字节字符)。

const OPEN_TAG: &str = "<think>";
const CLOSE_TAG: &str = "</think>";

/// 一个 delta 剥除后的双通道输出。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StrippedChunk {
    /// 正文通道:可直接直播 / 持久化的干净文本。
    pub text: String,
    /// 思考通道:剥下的 `<think>` 块内容(去向由调用方按
    /// thinking_enabled 决定)。
    pub reasoning: String,
}

/// `rest` 是否是 `<think>` 或 `</think>` 的**真**前缀(严格短于标签)。
/// 真前缀意味着标签可能被 SSE chunk 从中间切断,需要滞留等下一 delta。
/// 调用时 `rest` 必然以 `<` 开头。
fn is_split_tag_prefix(rest: &str) -> bool {
    (rest.len() < OPEN_TAG.len() && OPEN_TAG.starts_with(rest))
        || (rest.len() < CLOSE_TAG.len() && CLOSE_TAG.starts_with(rest))
}

/// 流式剥除状态机。生命周期与一条 assistant 消息对齐:每开始一条新消息
/// 重建一个实例,流结束时调 `finish` 放出残余。
#[derive(Debug, Default)]
pub struct ThinkStripper {
    /// true = 当前在 `<think>` 块内(普通内容进 reasoning 通道)。
    in_think: bool,
    /// 滞留的疑似标签前缀尾部(长度 ≤7,必然以 `<` 开头),等下一 delta
    /// 裁决;确认不是标签后原样放出。
    pending: String,
}

impl ThinkStripper {
    pub fn new() -> Self {
        Self::default()
    }

    /// 喂入一个 text delta,返回剥除后的双通道输出。
    pub fn push(&mut self, delta: &str) -> StrippedChunk {
        // 滞留尾部 + 新 delta 拼成完整缓冲重扫 —— 跨 delta 切半的标签
        // 在这里恢复成完整标签后被正常识别。
        let mut buf = std::mem::take(&mut self.pending);
        buf.push_str(delta);
        let mut out = StrippedChunk::default();
        let mut i = 0usize;
        while i < buf.len() {
            let rest = &buf[i..];
            let Some(lt) = rest.find('<') else {
                // 剩余没有 '<':整段进当前通道,收尾。
                self.push_segment(&mut out, rest);
                i = buf.len();
                break;
            };
            // '<' 之前的普通内容进当前通道。
            if lt > 0 {
                self.push_segment(&mut out, &rest[..lt]);
                i += lt;
            }
            let rest = &buf[i..];
            if !self.in_think && rest.starts_with(OPEN_TAG) {
                self.in_think = true;
                i += OPEN_TAG.len();
                continue;
            }
            if self.in_think && rest.starts_with(CLOSE_TAG) {
                self.in_think = false;
                i += CLOSE_TAG.len();
                continue;
            }
            if is_split_tag_prefix(rest) {
                // 疑似被 SSE chunk 切断的标签头:滞留,等下一 delta 裁决。
                break;
            }
            // 确认不是标签:'<' 是普通字符。孤立的 `</think>` 也走这里
            // —— Normal 态下不匹配 OPEN、滞留规则不命中完整标签,
            // 逐字符透出后整体原样保留。
            self.push_segment(&mut out, "<");
            i += 1; // '<' 是 ASCII,恰 1 字节
        }
        self.pending = buf[i..].to_string();
        out
    }

    /// 流收尾:滞留尾部已确认等不到更多字节、不可能是完整标签,按当前
    /// 通道原样放出。未闭合 think 的滞留碎片进 reasoning 通道(调用方按
    /// thinking_enabled 决定去向),不进 text。
    pub fn finish(self) -> StrippedChunk {
        let mut out = StrippedChunk::default();
        if self.in_think {
            out.reasoning = self.pending;
        } else {
            out.text = self.pending;
        }
        out
    }

    fn push_segment(&self, out: &mut StrippedChunk, seg: &str) {
        if self.in_think {
            out.reasoning.push_str(seg);
        } else {
            out.text.push_str(seg);
        }
    }
}

/// 一次性剥除完整 `<think>…</think>` 块(非流式,整字符串处理):
/// 块内容(含未闭合 `<think>` 到结尾的尾巴)丢弃,不还原 reasoning;
/// 孤立 `</think>` 原样保留。用于 conversation.rs 加载时清洗存量历史,
/// 语义与流式路径(push 全量 + finish 后只取 text)完全一致。
pub fn strip_think_blocks(input: &str) -> String {
    let mut stripper = ThinkStripper::new();
    let mut text = stripper.push(input).text;
    text.push_str(&stripper.finish().text);
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 把 full 以给定切分序列喂入,累计双通道输出 + finish 残余。
    fn run_split(full: &str, cuts: &[usize]) -> (String, String) {
        let mut s = ThinkStripper::new();
        let mut text = String::new();
        let mut reasoning = String::new();
        let mut prev = 0;
        let mut feed = |s: &mut ThinkStripper, seg: &str| {
            let out = s.push(seg);
            text.push_str(&out.text);
            reasoning.push_str(&out.reasoning);
        };
        for &cut in cuts {
            feed(&mut s, &full[prev..cut]);
            prev = cut;
        }
        feed(&mut s, &full[prev..]);
        let tail = s.finish();
        text.push_str(&tail.text);
        reasoning.push_str(&tail.reasoning);
        (text, reasoning)
    }

    #[test]
    fn whole_block_in_one_delta() {
        let (text, reasoning) = run_split("<think>english thought</think>正文", &[]);
        assert_eq!(text, "正文");
        assert_eq!(reasoning, "english thought");
    }

    /// 参数化:两种标签的每个切分点(全文每个字符边界)结果都必须与
    /// 整块一次到一致 —— 覆盖 `<thi`+`nk>`、`</thi`+`nk>` 等所有切半形态。
    #[test]
    fn tags_split_at_any_offset_behave_identically() {
        let full = "前言<think>思考 1</think>中段<think>思考 2</think>结尾";
        let (want_text, want_reasoning) = run_split(full, &[]);
        assert_eq!(want_text, "前言中段结尾");
        assert_eq!(want_reasoning, "思考 1思考 2");
        for cut in 1..full.len() {
            if !full.is_char_boundary(cut) {
                continue;
            }
            let (text, reasoning) = run_split(full, &[cut]);
            assert_eq!(text, want_text, "cut={cut} text drift");
            assert_eq!(reasoning, want_reasoning, "cut={cut} reasoning drift");
        }
    }

    /// 极端切分:逐字符喂入,且任何中间输出都不含标签碎片。
    #[test]
    fn tags_split_char_by_char_never_leak_partial_tags() {
        let full = "a<think>xyz</think>b";
        let mut s = ThinkStripper::new();
        let mut text = String::new();
        let mut reasoning = String::new();
        for ch in full.chars() {
            let mut buf = [0u8; 4];
            let out = s.push(ch.encode_utf8(&mut buf));
            // 本用例正文无合法 '<':text 里任何时候都不该出现标签前缀。
            assert!(
                !out.text.contains("<t") && !out.text.contains("</"),
                "partial tag leaked mid-stream: {:?}",
                out.text
            );
            text.push_str(&out.text);
            reasoning.push_str(&out.reasoning);
        }
        let tail = s.finish();
        text.push_str(&tail.text);
        reasoning.push_str(&tail.reasoning);
        assert_eq!(text, "ab");
        assert_eq!(reasoning, "xyz");
    }

    #[test]
    fn multiple_blocks() {
        let (text, reasoning) = run_split("<think>a</think>X<think>b</think>Y", &[]);
        assert_eq!(text, "XY");
        assert_eq!(reasoning, "ab");
    }

    /// 未闭合 `<think>` 到流结束:思考内容进 reasoning(调用方按
    /// thinking_enabled 决定丢弃),text 一个字符都不沾。
    #[test]
    fn unclosed_think_at_eof() {
        let (text, reasoning) = run_split("pre<think>没收尾的思考", &[]);
        assert_eq!(text, "pre");
        assert_eq!(reasoning, "没收尾的思考");
    }

    /// 孤立 `</think>`(无配对开始)按普通文本原样透出;切半也一样。
    #[test]
    fn orphan_close_tag_passthrough() {
        let (text, reasoning) = run_split("a</think>b", &[]);
        assert_eq!(text, "a</think>b");
        assert_eq!(reasoning, "");
        let (text2, reasoning2) = run_split("a</think>b", &[6]); // "a</thi" + "nk>b"
        assert_eq!(text2, "a</think>b");
        assert_eq!(reasoning2, "");
    }

    #[test]
    fn mid_content_block() {
        let (text, reasoning) = run_split("答:<think>mid</think>案", &[]);
        assert_eq!(text, "答:案");
        assert_eq!(reasoning, "mid");
    }

    #[test]
    fn empty_delta_is_identity() {
        let mut s = ThinkStripper::new();
        let out = s.push("前");
        assert_eq!(out.text, "前");
        let out = s.push("");
        assert_eq!(out, StrippedChunk::default());
        let out = s.push("后");
        assert_eq!(out.text, "后");
        assert_eq!(s.finish(), StrippedChunk::default());
    }

    #[test]
    fn pure_think_no_text() {
        let (text, reasoning) = run_split("<think>only</think>", &[]);
        assert_eq!(text, "");
        assert_eq!(reasoning, "only");
    }

    /// UTF-8 安全:多字节字符(中文/emoji)紧贴标签两侧,逐字符边界
    /// 切分后结果不变;非字符边界本来就不可能是 delta 切点(&str 入参)。
    #[test]
    fn utf8_multibyte_around_tags() {
        let full = "🙂前<think>思考🤔</think>后🚀";
        let (want_text, want_reasoning) = run_split(full, &[]);
        assert_eq!(want_text, "🙂前后🚀");
        assert_eq!(want_reasoning, "思考🤔");
        for cut in 1..full.len() {
            if !full.is_char_boundary(cut) {
                continue;
            }
            let (text, reasoning) = run_split(full, &[cut]);
            assert_eq!(text, want_text, "cut={cut}");
            assert_eq!(reasoning, want_reasoning, "cut={cut}");
        }
    }

    /// 滞留尾部确认不是标签后原样放出(误报场景)。
    #[test]
    fn false_alarm_prefix_released_verbatim() {
        // "<th" + "ere>" —— 不是标签,完整放出
        let (text, reasoning) = run_split("x<there>y", &[2]);
        assert_eq!(text, "x<there>y");
        assert_eq!(reasoning, "");
        // "</t" + "his>" —— 同样
        let (text2, _) = run_split("a</this>b", &[4]);
        assert_eq!(text2, "a</this>b");
    }

    /// think 块内部出现闭合标签的假前缀:不是 `</think>`,原样进
    /// reasoning,真正的闭合标签仍然生效。
    #[test]
    fn false_alarm_close_prefix_inside_think() {
        let (text, reasoning) = run_split("<think>笔记 </thing> 继续</think>done", &[]);
        assert_eq!(text, "done");
        assert_eq!(reasoning, "笔记 </thing> 继续");
    }

    /// 流恰好以标签真前缀收尾:finish 把滞留尾部按当前通道放出。
    #[test]
    fn stream_ends_on_tag_prefix() {
        let (text, reasoning) = run_split("abc</thi", &[]);
        assert_eq!(text, "abc</thi");
        assert_eq!(reasoning, "");
        // think 内的滞留碎片进 reasoning,不进 text
        let (text2, reasoning2) = run_split("<think>x</th", &[]);
        assert_eq!(text2, "");
        assert_eq!(reasoning2, "x</th");
    }

    #[test]
    fn nested_open_inside_think_stays_literal() {
        let (text, reasoning) = run_split("<think>a<think>b</think>c", &[]);
        assert_eq!(text, "c");
        assert_eq!(reasoning, "a<think>b");
    }

    // ─── strip_think_blocks 一次性函数 ──────────────────────────────────

    #[test]
    fn strip_think_blocks_one_shot() {
        assert_eq!(strip_think_blocks("<think>t</think>正文"), "正文");
        assert_eq!(
            strip_think_blocks("a<think>x</think>b<think>y</think>c"),
            "abc"
        );
        // 未闭合:到结尾的尾巴丢弃
        assert_eq!(strip_think_blocks("答<think>没收尾"), "答");
        // 孤立闭合:原样保留
        assert_eq!(strip_think_blocks("a</think>b"), "a</think>b");
        // 无标签:原样
        assert_eq!(strip_think_blocks("纯文本 🚀"), "纯文本 🚀");
        assert_eq!(strip_think_blocks(""), "");
        // 标签残片(无 `>`)不是标签,保留
        assert_eq!(strip_think_blocks("x<think"), "x<think");
    }
}
