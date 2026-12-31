// crates/kaya-core/src/llm/dsml.rs
//
// DeepSeek 系模型的原生工具调用协议是 DSML(DeepSeek Markup Language),
// 由服务端解析成结构化 `tool_calls`。当上游解析失败(思考模式交错、并发
// 下标签畸形、或缺 START 包裹 —— 见 vllm#48931 / #48089)时,整段 DSML
// 会原样漏进 `content` 通道,以纯文本形式到达 kaya。
//
// 2026-08-13 实测:用户问 "PI 代码量多大",最后一个 README 抓取被 8s
// host 超时杀掉后,模型决定改 grep 本地 pi_repo.json,但把工具调用输出成
// 了文本,`finish_reason="stop"`、`tool_calls=[]` —— 文本被当成最终答案
// 渲染,工具调用没有执行。会话 `c_d31b5f0090fe47d382e479366f45b46c`,
// audit session `s_0c7aa843`。
//
// 本模块在 agent loop 收尾处兜底:当本轮没有结构化 tool_calls 时,扫描
// assistant 文本,把形态完整的 DSML invoke 块解析回真实工具调用(仅工具名
// 在注册表内、参数完整时才执行),并从持久化文本里剥离 DSML;形态不完整 /
// 未知工具 / 参数非 JSON 的,剥离后附 user-facing 警告。
//
// 已实测的上游变体(都会在服务端解析失败后整段漏进 content):
// - 双竖线 `｜｜`(折叠为单竖线);
// - 空格变体 `<｜DSML｜ invoke`(管道符与标签名之间带空格,2026-09-14
//   audit s_ed15cff0,最终作答阶段 terminal_read 整段原样渲染 + 告警);
// - 包裹名别名 `<｜DSML｜calls>`(同会话,替代 canonical 的 tool_calls)。
// 后两者经下方归一化统一成 canonical 形态后再走原有解析。

use serde_json::{Map, Value};

/// 从 DSML 文本里恢复出的一条工具调用。
#[derive(Debug, Clone, PartialEq)]
pub struct SalvagedToolCall {
    pub name: String,
    pub args: Value,
}

/// `salvage_tool_calls` 的扫描结果。
#[derive(Debug, Clone, PartialEq)]
pub struct DsmlSalvage {
    /// 形态完整、可执行的工具调用(可能为空)。
    pub tool_calls: Vec<SalvagedToolCall>,
    /// 剥掉 DSML 工具调用区域后的文本;无 DSML 时等于原文。
    pub cleaned_text: String,
    /// DSML 存在但无法完整恢复时的 user-facing 警告。
    pub warning: Option<String>,
}

// DSML 使用全角竖线 `｜`(U+FF5C)作为分隔符。部分上游变体会输出双竖线
// `｜｜`,故解析前先折叠为单竖线。
const TC_OPEN: &str = "<｜DSML｜tool_calls>";
const TC_CLOSE: &str = "</｜DSML｜tool_calls>";
const INVOKE_OPEN: &str = "<｜DSML｜invoke";
const INVOKE_CLOSE: &str = "</｜DSML｜invoke>";
const PARAM_OPEN: &str = "<｜DSML｜parameter";
const PARAM_CLOSE: &str = "</｜DSML｜parameter>";

/// 扫描 assistant 文本,恢复其中 DSML 形式的工具调用。
pub fn salvage_tool_calls(content: &str) -> DsmlSalvage {
    // 折叠双竖线变体后再判断是否含 DSML 标记。双竖线变体 `<｜DSML｜｜…`
    // 不含子串 `<｜DSML｜`,若先做 fast-path 会漏判。
    let mut s = content.replace("｜｜", "｜");
    // 2026-09-14 变体归一化(audit s_ed15cff0):`<｜DSML｜` / `</｜DSML｜`
    // 与标签名之间的任意多个空格折叠掉;包裹别名 `calls` 归一为 canonical
    // `tool_calls`。与上方双竖线折叠同款暴露面:只在含 DSML 标记的文本上
    // 改动标记本身,参数值里的普通文本不含这些形态,不受影响。
    while s.contains("<｜DSML｜ ") {
        s = s.replace("<｜DSML｜ ", "<｜DSML｜");
    }
    while s.contains("</｜DSML｜ ") {
        s = s.replace("</｜DSML｜ ", "</｜DSML｜");
    }
    let s = s
        .replace("<｜DSML｜calls>", "<｜DSML｜tool_calls>")
        .replace("</｜DSML｜calls>", "</｜DSML｜tool_calls>");
    if !s.contains("<｜DSML｜") {
        return DsmlSalvage {
            tool_calls: Vec::new(),
            cleaned_text: content.to_string(),
            warning: None,
        };
    }

    // 逐个定位 `<｜DSML｜invoke …>…</｜DSML｜invoke>` 块并解析。
    let mut invokes: Vec<(usize, usize, Result<SalvagedToolCall, ()>)> = Vec::new();
    let mut search = 0usize;
    while let Some(rel_open) = s[search..].find(INVOKE_OPEN) {
        let open_start = search + rel_open;
        let Some(tag_end_rel) = s[open_start + INVOKE_OPEN.len()..].find('>') else {
            // 开标签没有闭合 `>`:畸形,记为坏块后停止扫描剩余(不可恢复)。
            invokes.push((open_start, s.len(), Err(())));
            break;
        };
        let tag_end = open_start + INVOKE_OPEN.len() + tag_end_rel + 1;
        let open_tag = &s[open_start..tag_end];
        let name = match extract_attr(open_tag, "name").filter(|n| !n.trim().is_empty()) {
            Some(n) => n,
            None => {
                // 无工具名 / 空工具名的 invoke 不可执行;把整块(含其参数与
                // 闭合标签)记为坏块剥离,再继续向后扫 —— 只记开标签会在
                // 无外层包裹时把 `</…parameter>`、`</…invoke>` 漏在文本里。
                let span_end = s[tag_end..]
                    .find(INVOKE_CLOSE)
                    .map(|r| tag_end + r + INVOKE_CLOSE.len())
                    .unwrap_or(s.len());
                invokes.push((open_start, span_end, Err(())));
                search = span_end;
                continue;
            }
        };
        let Some(close_rel) = s[tag_end..].find(INVOKE_CLOSE) else {
            // 缺 `</｜DSML｜invoke>`:截断,记为坏块并结束。
            invokes.push((open_start, s.len(), Err(())));
            break;
        };
        let close_start = tag_end + close_rel;
        let close_end = close_start + INVOKE_CLOSE.len();
        let inner = &s[tag_end..close_start];
        let result = parse_invoke_params(inner, &name);
        invokes.push((open_start, close_end, result));
        search = close_end;
    }

    let mut tool_calls = Vec::new();
    let mut malformed = false;
    for (_, _, r) in &invokes {
        match r {
            Ok(c) => tool_calls.push(c.clone()),
            Err(_) => malformed = true,
        }
    }

    let cleaned_text = strip_dsml(&s, &invokes);
    // DSML 标记存在但没有恢复出任何可执行调用(空包裹 / 截断 / 参数非法),
    // 或只恢复了部分(部分畸形)时,都提示用户 —— 而不是静默剥离。措辞用
    // "未能可靠执行" 以同时覆盖「一个都没执行」和「只执行了部分」两种。
    let warning = if tool_calls.is_empty() || malformed {
        Some(
            "模型以文本形式输出了一段工具调用标记(DSML),但结构不完整或参数非法,\
             未能可靠执行。请核对结果,或手动执行其中的命令。"
                .to_string(),
        )
    } else {
        None
    };

    DsmlSalvage {
        tool_calls,
        cleaned_text,
        warning,
    }
}

/// 从 `<… name="…" string="…">` 开标签里取属性值。
fn extract_attr(tag: &str, attr: &str) -> Option<String> {
    let needle = format!("{attr}=\"");
    let pos = tag.find(&needle)?;
    let rest = &tag[pos + needle.len()..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// 解析 invoke 内部的 `<｜DSML｜parameter …>` 列表,拼成参数 JSON。
fn parse_invoke_params(inner: &str, tool_name: &str) -> Result<SalvagedToolCall, ()> {
    let mut args = Map::new();
    let mut search = 0usize;
    while let Some(rel_open) = inner[search..].find(PARAM_OPEN) {
        let open_start = search + rel_open;
        let Some(tag_end_rel) = inner[open_start + PARAM_OPEN.len()..].find('>') else {
            return Err(());
        };
        let tag_end = open_start + PARAM_OPEN.len() + tag_end_rel + 1;
        let open_tag = &inner[open_start..tag_end];
        let name = extract_attr(open_tag, "name").ok_or(())?;
        let is_string = extract_attr(open_tag, "string")
            .map(|v| v == "true")
            .unwrap_or(false);
        let Some(close_rel) = inner[tag_end..].find(PARAM_CLOSE) else {
            return Err(());
        };
        let close_start = tag_end + close_rel;
        let value_raw = &inner[tag_end..close_start];
        let value = if is_string {
            Value::String(value_raw.to_string())
        } else {
            // string="false" 或缺省时,参数值是 JSON(对象/数组/字面量)。
            serde_json::from_str::<Value>(value_raw).map_err(|_| ())?
        };
        args.insert(name, value);
        search = close_start + PARAM_CLOSE.len();
    }
    Ok(SalvagedToolCall {
        name: tool_name.to_string(),
        args: Value::Object(args),
    })
}

/// 从文本里删掉 DSML 区域:优先删 `<｜DSML｜tool_calls>` 整段包裹,
/// 否则删各 invoke 块;重叠区域合并,其余文本原样保留。
fn strip_dsml(s: &str, invokes: &[(usize, usize, Result<SalvagedToolCall, ()>)]) -> String {
    let mut spans: Vec<(usize, usize)> = invokes.iter().map(|&(a, b, _)| (a, b)).collect();
    // 剥掉所有 `<｜DSML｜tool_calls>` 包裹(一条回复可能漏多个),而不是只
    // 处理第一个 —— 否则第二段起包裹的 open/close 标签会残留在文本里。
    let mut cursor = 0usize;
    while let Some(rel_open) = s[cursor..].find(TC_OPEN) {
        let open = cursor + rel_open;
        let after = open + TC_OPEN.len();
        match s[after..].find(TC_CLOSE) {
            Some(rel_close) => {
                let close_end = after + rel_close + TC_CLOSE.len();
                spans.push((open, close_end));
                cursor = close_end;
            }
            None => {
                // 2026-09-14:未闭合的包裹与未闭合 invoke 同款处理 —— 剥到
                // 文本末尾。否则截断泄露里 invoke 块被剥、开标签
                // `<｜DSML｜tool_calls>` 却残留在用户可见文本里。
                spans.push((open, s.len()));
                break;
            }
        }
    }
    spans.retain(|&(a, b)| a < b);
    spans.sort_unstable();

    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (a, b) in spans {
        if let Some(last) = merged.last_mut() {
            if a <= last.1 {
                last.1 = last.1.max(b);
                continue;
            }
        }
        merged.push((a, b));
    }

    let mut out = String::with_capacity(s.len());
    let mut cursor = 0usize;
    for (a, b) in merged {
        if a > cursor {
            out.push_str(&s[cursor..a]);
        }
        cursor = b.max(cursor);
    }
    if cursor < s.len() {
        out.push_str(&s[cursor..]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canonical() -> &'static str {
        "<｜DSML｜tool_calls>\n\
         <｜DSML｜invoke name=\"run_shell\">\n\
         <｜DSML｜parameter name=\"command\" string=\"true\">grep -E '\"(full_name|description)\"' /Users/example/.kaya/pi_repo.json | head -20</｜DSML｜parameter>\n\
         </｜DSML｜invoke>\n\
         </｜DSML｜tool_calls>"
    }

    #[test]
    fn recovers_canonical_single_tool_call() {
        let s = salvage_tool_calls(canonical());
        assert_eq!(s.tool_calls.len(), 1);
        assert_eq!(s.tool_calls[0].name, "run_shell");
        assert_eq!(
            s.tool_calls[0].args,
            serde_json::json!({"command": "grep -E '\"(full_name|description)\"' /Users/example/.kaya/pi_repo.json | head -20"})
        );
        assert!(s.warning.is_none(), "well-formed DSML must not warn");
        assert_eq!(s.cleaned_text, "");
    }

    #[test]
    fn returns_unchanged_for_plain_text() {
        let plain = "PI 是一个 AI agent 工具包,大约几十万行代码。";
        let s = salvage_tool_calls(plain);
        assert!(s.tool_calls.is_empty());
        assert!(s.warning.is_none());
        assert_eq!(s.cleaned_text, plain);
    }

    #[test]
    fn strips_only_dsml_region_preserving_prose() {
        let mixed = format!("先说结论:\n{}\n上面是执行的命令。", canonical());
        let s = salvage_tool_calls(&mixed);
        assert_eq!(s.tool_calls.len(), 1);
        assert!(!s.cleaned_text.contains("DSML"));
        assert!(s.cleaned_text.contains("先说结论"));
        assert!(s.cleaned_text.contains("上面是执行的命令"));
    }

    #[test]
    fn recovers_orphan_invoke_without_wrapper() {
        // vLLM #48931 的 orphan-invoke 场景:没有 `<｜DSML｜tool_calls>` 包裹。
        let orphan = "<｜DSML｜invoke name=\"list_dir\">\
                      <｜DSML｜parameter name=\"path\" string=\"true\">/Users/example</｜DSML｜parameter>\
                      </｜DSML｜invoke>";
        let s = salvage_tool_calls(orphan);
        assert_eq!(s.tool_calls.len(), 1);
        assert_eq!(s.tool_calls[0].name, "list_dir");
        assert_eq!(
            s.tool_calls[0].args,
            serde_json::json!({"path": "/Users/example"})
        );
    }

    #[test]
    fn tolerates_doubled_pipe_variant() {
        let doubled = canonical().replace("｜", "｜｜");
        let s = salvage_tool_calls(&doubled);
        assert_eq!(s.tool_calls.len(), 1);
        assert_eq!(s.tool_calls[0].name, "run_shell");
    }

    #[test]
    fn recovers_object_args_without_string_flag() {
        // string="false"(或缺失)时,参数值是 JSON。
        let text = "<｜DSML｜tool_calls>\
                    <｜DSML｜invoke name=\"run_shell\">\
                    <｜DSML｜parameter name=\"opts\" string=\"false\">{\"dry_run\":true,\"n\":3}</｜DSML｜parameter>\
                    </｜DSML｜invoke>\
                    </｜DSML｜tool_calls>";
        let s = salvage_tool_calls(text);
        assert_eq!(s.tool_calls.len(), 1);
        assert_eq!(
            s.tool_calls[0].args,
            serde_json::json!({"opts": {"dry_run": true, "n": 3}})
        );
    }

    #[test]
    fn recovers_multiple_tool_calls() {
        let text = "<｜DSML｜tool_calls>\
                    <｜DSML｜invoke name=\"list_dir\">\
                    <｜DSML｜parameter name=\"path\" string=\"true\">/tmp</｜DSML｜parameter>\
                    </｜DSML｜invoke>\
                    <｜DSML｜invoke name=\"run_shell\">\
                    <｜DSML｜parameter name=\"command\" string=\"true\">echo hi</｜DSML｜parameter>\
                    </｜DSML｜invoke>\
                    </｜DSML｜tool_calls>";
        let s = salvage_tool_calls(text);
        assert_eq!(s.tool_calls.len(), 2);
        assert_eq!(s.tool_calls[0].name, "list_dir");
        assert_eq!(s.tool_calls[1].name, "run_shell");
    }

    #[test]
    fn warns_and_recovers_nothing_for_truncated_invoke() {
        let text = "<｜DSML｜tool_calls>\
                    <｜DSML｜invoke name=\"run_shell\">\
                    <｜DSML｜parameter name=\"command\" string=\"true\">echo hi";
        let s = salvage_tool_calls(text);
        assert!(s.tool_calls.is_empty());
        assert!(s.warning.is_some(), "truncated DSML must warn");
    }

    #[test]
    fn warns_when_dsml_marker_present_but_no_invoke() {
        // 只有 `<｜DSML｜tool_calls>` 包裹、里面没有 invoke —— 同样是
        // DSML 泄漏,但没有可执行调用,必须提示而不是静默剥离。
        let text = "<｜DSML｜tool_calls></｜DSML｜tool_calls>";
        let s = salvage_tool_calls(text);
        assert!(s.tool_calls.is_empty());
        assert!(s.warning.is_some(), "empty DSML wrapper must warn");
        assert!(!s.cleaned_text.contains("DSML"));
    }

    #[test]
    fn warns_and_strips_invoke_with_empty_name() {
        // 空 `name=""` 不能执行,也不能只留半个块在文本里。
        let text = "<｜DSML｜invoke name=\"\">\
                    <｜DSML｜parameter name=\"command\" string=\"true\">echo hi</｜DSML｜parameter>\
                    </｜DSML｜invoke>";
        let s = salvage_tool_calls(text);
        assert!(s.tool_calls.is_empty());
        assert!(s.warning.is_some());
        assert_eq!(s.cleaned_text, "");
    }

    #[test]
    fn strips_all_wrapper_regions() {
        // 一条回复漏出两段 DSML 包裹时,两段的 open/close 标签都要剥掉。
        let text = "<｜DSML｜tool_calls>\
                    <｜DSML｜invoke name=\"run_shell\">\
                    <｜DSML｜parameter name=\"command\" string=\"true\">echo a</｜DSML｜parameter>\
                    </｜DSML｜invoke>\
                    </｜DSML｜tool_calls>\
                    <｜DSML｜tool_calls>\
                    <｜DSML｜invoke name=\"list_dir\">\
                    <｜DSML｜parameter name=\"path\" string=\"true\">/tmp</｜DSML｜parameter>\
                    </｜DSML｜invoke>\
                    </｜DSML｜tool_calls>";
        let s = salvage_tool_calls(text);
        assert_eq!(s.tool_calls.len(), 2);
        assert_eq!(s.cleaned_text, "");
    }

    #[test]
    fn warns_and_recovers_nothing_for_non_json_args() {
        let text = "<｜DSML｜tool_calls>\
                    <｜DSML｜invoke name=\"run_shell\">\
                    <｜DSML｜parameter name=\"opts\" string=\"false\">not-json</｜DSML｜parameter>\
                    </｜DSML｜invoke>\
                    </｜DSML｜tool_calls>";
        let s = salvage_tool_calls(text);
        assert!(s.tool_calls.is_empty());
        assert!(s.warning.is_some());
    }
    #[test]
    fn recovers_space_variant_tags_and_calls_wrapper() {
        // 2026-09-14 实测变体(audit s_ed15cff0):上游模型在 `<｜DSML｜` 与
        // 标签名之间输出空格(`<｜DSML｜ invoke`),包裹名也不是
        // `tool_calls` 而是 `calls` —— 服务端解析失败整段漏进 content,
        // 而 salvage 的精确子串匹配同样认不出 → 原样渲染 + 告警。
        let text = "<｜DSML｜ calls>\n\
                    <｜DSML｜ invoke name=\"terminal_read\">\n\
                    <｜DSML｜ parameter name=\"tab_id\" string=\"true\">a8d3fef7-69c2</｜DSML｜ parameter>\n\
                    <｜DSML｜ parameter name=\"tail_kb\" string=\"false\">32</｜DSML｜ parameter>\n\
                    </｜DSML｜ invoke>\n\
                    </｜DSML｜ calls>";
        let s = salvage_tool_calls(text);
        assert_eq!(s.tool_calls.len(), 1, "space variant must recover");
        assert_eq!(s.tool_calls[0].name, "terminal_read");
        assert_eq!(
            s.tool_calls[0].args,
            serde_json::json!({"tab_id": "a8d3fef7-69c2", "tail_kb": 32})
        );
        assert!(s.warning.is_none(), "fully recovered variant must not warn");
        assert_eq!(s.cleaned_text.trim(), "", "variant tags must be stripped");
    }

    #[test]
    fn space_variant_truncated_still_strips_and_warns() {
        // 空格变体 + 截断:剥掉标记(含 `calls` 包裹残余),告警保留。
        let text = "结论前缀\
                    <｜DSML｜ calls>\
                    <｜DSML｜ invoke name=\"run_shell\">\
                    <｜DSML｜ parameter name=\"command\" string=\"true\">echo hi";
        let s = salvage_tool_calls(text);
        assert!(s.tool_calls.is_empty());
        assert!(s.warning.is_some());
        assert!(!s.cleaned_text.contains("DSML"), "no DSML residue");
        assert!(s.cleaned_text.contains("结论前缀"));
    }
}
