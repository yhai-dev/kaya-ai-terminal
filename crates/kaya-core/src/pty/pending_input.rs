//! 仅保存在写请求内存中的未提交输入证明；不赋予新权限，不写入持久层。
use crate::pty::screen::ScreenSnapshot;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// 与正文长度/回显预测无关的空输入证书；仅由已知原生空锚和光标位置产生。
pub struct EmptyInputBaseline {
    text: String,
    rows: u16,
    cols: u16,
    cursor_row: u16,
    cursor_col: u16,
}
impl EmptyInputBaseline {
    pub fn capture(agent: &str, baseline: &ScreenSnapshot) -> Option<Self> {
        empty_input_layout(agent, baseline)?;
        Some(Self {
            text: baseline.text.clone(),
            rows: baseline.rows,
            cols: baseline.cols,
            cursor_row: baseline.cursor_row,
            cursor_col: baseline.cursor_col,
        })
    }
    pub fn unchanged(&self, current: &ScreenSnapshot) -> bool {
        self.text == current.text
            && self.rows == current.rows
            && self.cols == current.cols
            && self.cursor_row == current.cursor_row
            && self.cursor_col == current.cursor_col
    }
}

struct EmptyInputLayout {
    row: usize,
    first: String,
    continuation: String,
    suffix: String,
    capacity: usize,
}

pub struct PendingInputEcho {
    expected: Option<String>,
    rows: u16,
    cols: u16,
}
impl PendingInputEcho {
    pub fn capture(agent: &str, baseline: &ScreenSnapshot, body: &[u8]) -> Self {
        let expected = expected_echo(agent, baseline, body);
        Self {
            expected,
            rows: baseline.rows,
            cols: baseline.cols,
        }
    }
    pub fn matches(&self, current: &ScreenSnapshot) -> bool {
        self.rows == current.rows
            && self.cols == current.cols
            && self.expected.as_deref() == Some(current.text.as_str())
    }
}

fn empty_input_layout(agent: &str, baseline: &ScreenSnapshot) -> Option<EmptyInputLayout> {
    let rows: Vec<&str> = baseline.text.split('\n').collect();
    let row = usize::from(baseline.cursor_row);
    let line = rows.get(row)?;
    let indent: String = line.chars().take_while(|c| *c == ' ').collect();
    let trimmed = line.trim();
    let (first, continuation, suffix) = match agent {
        "claude-code" if trimmed == "❯" => {
            (format!("{indent}❯ "), format!("{indent}  "), String::new())
        }
        "codex" if trimmed == "› Ask Codex to do anything" => {
            (format!("{indent}› "), format!("{indent}  "), String::new())
        }
        "kimi-code"
            if trimmed.starts_with("│ >")
                && trimmed.ends_with('│')
                && trimmed
                    .trim_start_matches("│ >")
                    .trim_end_matches('│')
                    .trim()
                    .is_empty() =>
        {
            (
                format!("{indent}│ > "),
                format!("{indent}│   "),
                " │".into(),
            )
        }
        "opencode" if trimmed == "┃" => {
            (format!("{indent}┃ "), format!("{indent}┃ "), String::new())
        }
        _ => return None,
    };
    if usize::from(baseline.cursor_col) != UnicodeWidthStr::width(first.as_str()) {
        return None;
    }
    let line_width = if suffix.is_empty() {
        usize::from(baseline.cols)
    } else {
        // 框内宽度来自本次真实网格的输入行，绝不猜测窗口宽度或去重行。
        UnicodeWidthStr::width(*line)
    };
    if line_width > usize::from(baseline.cols) {
        return None;
    }
    let capacity = line_width.checked_sub(
        UnicodeWidthStr::width(first.as_str()) + UnicodeWidthStr::width(suffix.as_str()),
    )?;
    if capacity == 0 {
        return None;
    }
    if agent == "opencode" {
        let start = rows[..row]
            .iter()
            .rposition(|line| !line.trim_start().starts_with('┃'))
            .map_or(0, |index| index + 1);
        let end = rows
            .iter()
            .enumerate()
            .skip(row + 1)
            .find(|(_, line)| line.trim_start().starts_with("╹▀"))
            .map(|(index, _)| index)?;
        let mut status = false;
        for line in &rows[start..end] {
            let content = line.trim();
            if content == "┃" {
                continue;
            }
            let status_line = content.split_whitespace().collect::<Vec<_>>().join(" ");
            if status_line.starts_with("┃ Build ·") || status_line.starts_with("┃ Plan ·") {
                if status {
                    return None;
                }
                status = true;
                continue;
            }
            return None;
        }
        if !status {
            return None;
        }
    }
    if agent == "kimi-code" {
        let mut closed = false;
        for line in rows.iter().skip(row + 1) {
            let trimmed = line.trim();
            if trimmed.starts_with('╰') && trimmed.ends_with('╯') {
                closed = true;
                break;
            }
            let inner = trimmed.strip_prefix('│')?.strip_suffix('│')?;
            if !inner.trim().is_empty() {
                return None;
            }
        }
        if !closed {
            return None;
        }
    }
    if agent == "claude-code" {
        // 多行草稿的续行以两个空格起首；空首行不等于整个输入为空。
        for line in rows.iter().skip(row + 1) {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.chars().all(|ch| ch == '─') {
                break;
            }
            if line.starts_with("  ") {
                return None;
            }
            break;
        }
    }
    Some(EmptyInputLayout {
        row,
        first,
        continuation,
        suffix,
        capacity,
    })
}

// 只认已经观测到的空输入锚；完整画面的其他行必须逐字相同。
fn expected_echo(agent: &str, baseline: &ScreenSnapshot, body: &[u8]) -> Option<String> {
    let body = std::str::from_utf8(body).ok()?;
    if body.is_empty() || body.chars().any(|c| c.is_control()) {
        return None;
    }
    let EmptyInputLayout {
        row,
        first,
        continuation,
        suffix,
        capacity,
    } = empty_input_layout(agent, baseline)?;
    let mut rows: Vec<String> = baseline.text.split('\n').map(str::to_owned).collect();
    let mut segments = vec![String::new()];
    let mut width = 0;
    for ch in body.chars() {
        let char_width = UnicodeWidthChar::width(ch)?;
        if char_width > capacity {
            return None;
        }
        if width + char_width > capacity {
            segments.push(String::new());
            width = 0;
        }
        segments.last_mut()?.push(ch);
        width += char_width;
    }
    let inserted: Vec<String> = segments
        .into_iter()
        .enumerate()
        .map(|(i, segment)| {
            let prefix = if i == 0 { &first } else { &continuation };
            if suffix.is_empty() {
                format!("{prefix}{segment}")
            } else {
                let padding = capacity - UnicodeWidthStr::width(segment.as_str());
                format!("{prefix}{segment}{}{suffix}", " ".repeat(padding))
            }
        })
        .collect();
    rows.splice(row..=row, inserted);
    // 顶部滚动会丢失原帧，无法再证明整个差异仅来自本次输入。
    if rows.len() > usize::from(baseline.rows) {
        return None;
    }
    Some(rows.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn snapshot(text: &str, cols: u16) -> ScreenSnapshot {
        ScreenSnapshot {
            text: text.into(),
            cursor_row: 1,
            cursor_col: 2,
            rows: 24,
            cols,
        }
    }
    #[test]
    fn empty_input_certificate_is_independent_from_payload_prediction() {
        let baseline = snapshot("result\n❯ \nfooter", 20);
        let empty =
            EmptyInputBaseline::capture("claude-code", &baseline).expect("known empty input");
        assert!(empty.unchanged(&baseline));
        let large = "a large multiline payload\n".repeat(100);
        let prediction = PendingInputEcho::capture("claude-code", &baseline, large.as_bytes());
        assert!(!prediction.matches(&baseline));
        let mut moved = snapshot("result\n❯ \nfooter", 20);
        moved.cursor_col = 3;
        assert!(!empty.unchanged(&moved));
    }

    #[test]
    fn empty_input_certificate_rejects_drafts_including_empty_continuation_rows() {
        for (agent,text,row,col) in [
            ("claude-code","result\n❯ existing draft\nfooter",1,2),
            ("claude-code","result\n❯ \n  existing draft\n────────────────────\nfooter",1,2),
            ("codex","result\n› existing draft\nfooter",1,2),
            ("kimi-code","result\n│ >        │\n│  existing draft │\n╰──────────╯",1,4),
            ("opencode","result\n┃ existing draft\n┃ \n┃ Build · Model · low\n╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\nctrl+p commands",2,2),
            ("opencode","result\n┃ \nunknown footer",1,2),
        ] {
            let frame=ScreenSnapshot{cursor_row:row,cursor_col:col,..snapshot(text,80)};
            assert!(EmptyInputBaseline::capture(agent,&frame).is_none(),"{agent}: {text}");
        }
    }

    #[test]
    fn exact_short_echo_and_deterministic_cjk_wrap_are_allowed() {
        for (body, cols, echo) in [
            ("hello", 20, "result\n❯ hello\nfooter"),
            (
                "1234567890abcdefghij",
                12,
                "result\n❯ 1234567890\n  abcdefghij\nfooter",
            ),
            (
                "中文任务中文任务",
                12,
                "result\n❯ 中文任务中\n  文任务\nfooter",
            ),
        ] {
            let baseline = snapshot("result\n❯ \nfooter", cols);
            let proof = PendingInputEcho::capture("claude-code", &baseline, body.as_bytes());
            assert!(
                proof.matches(&snapshot(echo, cols)),
                "exact body echo: {body}"
            );
            assert!(!proof.matches(&snapshot(&format!("{echo}\nunexpected output"), cols)));
            assert!(!proof.matches(&snapshot(echo, cols + 1)));
        }
    }
    #[test]
    fn known_codex_and_opencode_anchors_replace_only_the_input_row() {
        for (agent, baseline, echo) in [
            (
                "codex",
                "result\n› Ask Codex to do anything\nfooter",
                "result\n› goal\nfooter",
            ),
            (
                "opencode",
                "result\n┃ \n┃ Build · Model · low\n╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\nctrl+p commands",
                "result\n┃ goal\n┃ Build · Model · low\n╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\nctrl+p commands",
            ),
        ] {
            let before = snapshot(baseline, 80);
            let proof = PendingInputEcho::capture(agent, &before, b"goal");
            assert!(proof.matches(&snapshot(echo, 80)));
            assert!(!proof.matches(&snapshot(&echo.replace("result", "new result"), 80)));
        }
    }
    #[test]
    fn unrelated_output_and_unknown_input_layout_never_become_echo() {
        let baseline = snapshot("result\n❯ \nfooter", 20);
        let proof = PendingInputEcho::capture("claude-code", &baseline, b"goal");
        for text in [
            "new result\n❯ goal\nfooter",
            "result\n❯ goal extra\nfooter",
            "result\n❯ goal\nWaiting\nfooter",
        ] {
            assert!(!proof.matches(&snapshot(text, 20)));
        }
        let unknown = PendingInputEcho::capture("unknown", &baseline, b"goal");
        assert!(!unknown.matches(&snapshot("result\n❯ goal\nfooter", 20)));
    }
    #[test]
    fn boxed_kimi_input_preserves_border_and_all_other_rows() {
        let baseline = ScreenSnapshot {
            cursor_col: 4,
            ..snapshot("result\n│ >        │\n╰──────────╯\nfooter", 12)
        };
        let proof = PendingInputEcho::capture("kimi-code", &baseline, "中文任务".as_bytes());
        assert!(proof.matches(&snapshot(
            "result\n│ > 中文任 │\n│   务     │\n╰──────────╯\nfooter",
            12
        )));
        assert!(!proof.matches(&snapshot(
            "result\n│ > 中文任 │\n│   务     │\n╰──────────╯\n[1 task running]",
            12
        )));
    }
}
