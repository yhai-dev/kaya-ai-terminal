//! isolated-test 原生等待提示形状，只返回闭集摘要。
pub(crate) mod action;

use kaya_core::pty::screen_frame::ScreenFrame;

pub(crate) fn valid_nonce(nonce: &str) -> bool {
    nonce.len() == 20
        && nonce.starts_with("g2w-")
        && nonce.as_bytes()[4..]
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
}

// 直接检查本帧原始文本和已实证的选项焦点标记；不调用 watcher 的 waiting /
// active_dialog parser，避免以被测投影作为真值。不认识的版本形态返回 false。
pub(crate) fn raw_wait_prompt_matches(
    agent: &str,
    kind: &str,
    frame: &ScreenFrame,
    nonce: &str,
) -> bool {
    wait_prompt_reason_matched(raw_wait_prompt_reason(agent, kind, frame, nonce))
}

fn wait_prompt_reason_matched(reason: &str) -> bool {
    matches!(reason, "matched" | "matched_hidden_panel")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum HiddenFocus {
    First,
    Second,
}

fn raw_wait_prompt_reason(
    agent: &str,
    kind: &str,
    frame: &ScreenFrame,
    nonce: &str,
) -> &'static str {
    raw_wait_prompt_details(agent, kind, frame, nonce).0
}

fn raw_wait_prompt_details(
    agent: &str,
    kind: &str,
    frame: &ScreenFrame,
    nonce: &str,
) -> (&'static str, Option<HiddenFocus>) {
    let mut focus = None;
    let reason = raw_wait_prompt_reason_inner(agent, kind, frame, nonce, &mut focus);
    (reason, focus)
}

fn raw_wait_prompt_reason_inner(
    agent: &str,
    kind: &str,
    frame: &ScreenFrame,
    nonce: &str,
    hidden_focus: &mut Option<HiddenFocus>,
) -> &'static str {
    if agent != "kimi-code" || !valid_nonce(nonce) || !["input", "permission"].contains(&kind) {
        return "gate_rejected";
    }
    match frame.text.matches(nonce).count() {
        0 => return "nonce_missing",
        1 => {}
        _ => return "nonce_ambiguous",
    }
    let lines: Vec<_> = frame.text.lines().map(str::trim).collect();
    let (header, required, focus, footer) = match kind {
        "input" => (
            format!("? Choose {nonce}?"),
            vec!["[1] First".to_string(), "[2] Second".to_string()],
            '→',
            true,
        ),
        "permission" => (
            "▶ Run this command?".to_string(),
            vec![
                "1. Approve once".to_string(),
                "2. Approve for this session".to_string(),
                "3. Reject".to_string(),
            ],
            '▶',
            false,
        ),
        _ => return "gate_rejected",
    };
    let anchors: Vec<_> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, line)| (*line == header).then_some(i))
        .collect();
    let start = match anchors.as_slice() {
        [row] => *row,
        [] => return "heading_missing",
        _ => return "heading_ambiguous",
    };
    let end = (start + 24).min(lines.len());
    // 下面出现活输入框代表历史提示已关闭，不可当作现时提示。
    if lines[start + 1..]
        .iter()
        .any(|line| line.starts_with("│ >") && line.ends_with('│'))
    {
        return "composer_in_view";
    }
    if kind == "permission" {
        let command = format!("$ printf kaya_fixture_{nonce}");
        if lines[start + 1..end]
            .iter()
            .filter(|line| **line == command)
            .count()
            != 1
        {
            return "command_unproven";
        }
    }
    let mut position = start + 1;
    let mut focused = 0;
    let mut focused_row = None;
    for option in required {
        let mut found = None;
        for (offset, line) in lines[position..end].iter().enumerate() {
            let (selected, text) = match line.strip_prefix(focus) {
                Some(rest) => (true, rest.trim_start()),
                None => (false, *line),
            };
            if text == option {
                if found.is_some() {
                    return "option_ambiguous";
                }
                found = Some((position + offset, selected));
            }
        }
        let Some((row, selected)) = found else {
            return "option_missing";
        };
        focused += usize::from(selected);
        if selected {
            focused_row = Some(row);
        }
        position = row + 1;
    }
    if focused != 1 {
        return "focus_unproven";
    }
    if kind == "input" && frame.cursor_hidden == Some(true) {
        // Kimi 的前台单选用文本箭头，终端硬件光标实际隐藏。
        // 只接受完整的合成问答弹层，不能凭隐藏位或历史箭头单独确认。
        return hidden_kimi_fixture_panel_reason(&lines, start, hidden_focus);
    }
    if focused_row != Some(usize::from(frame.cursor.row)) {
        return "caret_unproven";
    }
    if footer
        && !lines[position..end]
            .iter()
            .any(|line| line.contains("↑↓ select") && line.contains("esc cancel"))
    {
        return "help_unproven";
    }
    "matched"
}

fn hidden_kimi_fixture_panel_reason(
    lines: &[&str],
    prompt_row: usize,
    hidden_focus: &mut Option<HiddenFocus>,
) -> &'static str {
    let border =
        |line: &str| line.chars().count() >= 8 && line.chars().all(|character| character == '─');
    let mut above = lines[..prompt_row]
        .iter()
        .rev()
        .copied()
        .filter(|line| !line.is_empty());
    let Some(tabs) = above.next() else {
        return "hidden_header_unproven";
    };
    if tabs.split_whitespace().ne(["Choice", "Submit"])
        || above.next() != Some("question")
        || !above.next().is_some_and(border)
    {
        return "hidden_header_unproven";
    }

    let mut body = lines[prompt_row + 1..]
        .iter()
        .copied()
        .filter(|line| !line.is_empty());
    let focus = match (
        body.next(),
        body.next(),
        body.next(),
        body.next(),
        body.next(),
    ) {
        (
            Some("→ [1] First"),
            Some("First option"),
            Some("[2] Second"),
            Some("Second option"),
            Some("[3] Other"),
        ) => HiddenFocus::First,
        (
            Some("[1] First"),
            Some("First option"),
            Some("→ [2] Second"),
            Some("Second option"),
            Some("[3] Other"),
        ) => HiddenFocus::Second,
        _ => return "hidden_options_unproven",
    };
    if !body.next().is_some_and(|help| {
        help.split_whitespace().eq([
            "↑↓",
            "select",
            "1-3",
            "/",
            "↵",
            "choose",
            "←/→/tab",
            "switch",
            "esc",
            "cancel",
        ])
    }) {
        return "hidden_help_unproven";
    }
    // 关闭边框必须是当前帧最后一非空行；可见的屏幕残留和额外叠层保持未知。
    match body.next() {
        None => return "hidden_bottom_missing",
        Some(line) if !border(line) => return "hidden_bottom_shape_unproven",
        Some(_) => {}
    }
    if body.next().is_some() {
        return "hidden_trailing_visible";
    }
    *hidden_focus = Some(focus);
    "matched_hidden_panel"
}

fn bound_wait_prompt_observation(
    current: bool,
    reason: &'static str,
    size: Option<(u16, u16)>,
    focus: Option<HiddenFocus>,
) -> (&'static str, Option<(u16, u16)>, Option<HiddenFocus>) {
    if current {
        (reason, size, focus)
    } else {
        ("binding_changed", None, None)
    }
}

#[derive(serde::Serialize)]
#[serde(untagged)]
pub(crate) enum WaitPromptReply {
    Matches(bool),
    Reason(&'static str),
    Geometry {
        reason: &'static str,
        rows: Option<u16>,
        cols: Option<u16>,
        focus: Option<HiddenFocus>,
    },
}

/// 只读隔离诊断：单次同帧 raw 结构 + 前后 OS / PTY / writer 身份。
/// 默认返回布尔值，诊断可附同帧的终端尺寸。
#[tauri::command]
pub(crate) async fn verify_wait_prompt<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    tab_id: String,
    agent_id: String,
    expected_generation: String,
    expected_session: String,
    kind: String,
    nonce: String,
    diagnostic: Option<bool>,
    geometry: Option<bool>,
) -> WaitPromptReply {
    use tauri::Manager;
    let reply = |reason, size: Option<(u16, u16)>, focus| match (diagnostic, geometry) {
        (Some(true), Some(true)) => WaitPromptReply::Geometry {
            reason,
            rows: size.map(|(rows, _)| rows),
            cols: size.map(|(_, cols)| cols),
            focus,
        },
        (Some(true), _) => WaitPromptReply::Reason(reason),
        _ => WaitPromptReply::Matches(wait_prompt_reason_matched(reason)),
    };
    if !crate::isolated_test::in_memory_backend_allowed(
        &crate::verify_webdriver::gate_for_identifier(&app.config().identifier),
    ) || agent_id != "kimi-code"
        || !["input", "permission"].contains(&kind.as_str())
        || !valid_nonce(&nonce)
        || [&tab_id, &expected_generation, &expected_session]
            .iter()
            .any(|v| v.is_empty() || v.len() > 128)
    {
        return reply("gate_rejected", None, None);
    }
    let task = tauri::async_runtime::spawn_blocking(move || {
        let pty = app.state::<crate::pty_tauri::PtyState>();
        let catalog = kaya_core::agents::catalog::load_catalog();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        let before_pty = pty.observation_identity(&tab_id)?;
        let before = crate::agent_runtime_config_tauri::sample_instance_info(
            &pty.terminal_writers,
            &tab_id,
            &catalog,
            deadline,
        )
        .ok()?;
        let entry = kaya_core::pty::history::get_history_entry(&pty.terminal_history, &tab_id)?;
        let grid = entry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .live_grid_handle()?;
        let frame = grid.lock().observation_frame(std::time::Instant::now());
        let (reason, focus) = raw_wait_prompt_details(&agent_id, &kind, &frame, &nonce);
        let after = crate::agent_runtime_config_tauri::sample_instance_info(
            &pty.terminal_writers,
            &tab_id,
            &catalog,
            deadline,
        )
        .ok()?;
        let after_pty = pty.observation_identity(&tab_id)?;
        let after_entry =
            kaya_core::pty::history::get_history_entry(&pty.terminal_history, &tab_id)?;
        let after_grid = after_entry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .live_grid_handle()?;
        let current = std::sync::Arc::ptr_eq(&entry, &after_entry)
            && std::sync::Arc::ptr_eq(&grid, &after_grid)
            && crate::verify_webdriver::composer_binding_stable(
                &agent_id,
                &expected_generation,
                &expected_session,
                Some((
                    &before.agent_id,
                    &before.generation,
                    &before_pty.session_id,
                    &before_pty.writer_registration,
                )),
                Some((
                    &after.agent_id,
                    &after.generation,
                    &after_pty.session_id,
                    &after_pty.writer_registration,
                )),
            );
        Some(bound_wait_prompt_observation(
            current,
            reason,
            Some((frame.rows, frame.cols)),
            focus,
        ))
    });
    let (reason, size, focus) =
        match tokio::time::timeout(std::time::Duration::from_secs(5), task).await {
            Ok(Ok(Some(outcome))) => outcome,
            _ => ("probe_unavailable", None, None),
        };
    reply(reason, size, focus)
}

#[cfg(test)]
mod tests {
    use super::{raw_wait_prompt_matches, raw_wait_prompt_reason};
    use kaya_core::pty::screen_frame::ScreenFrame;

    const NONCE: &str = "g2w-0123456789abcdef";
    #[test]
    fn geometry_reply_exposes_unknown_focus_as_null() {
        let reply = super::WaitPromptReply::Geometry {
            reason: "binding_changed",
            rows: None,
            cols: None,
            focus: None,
        };
        assert_eq!(
            serde_json::to_value(reply).unwrap(),
            serde_json::json!({"reason":"binding_changed","rows":null,"cols":null,"focus":null})
        );
    }

    #[test]
    fn complete_hidden_panel_exposes_only_its_selected_ordinal() {
        let first = format!("────────────────\nquestion\n\nChoice   Submit\n\n? Choose {NONCE}?\n\n→ [1] First\nFirst option\n[2] Second\nSecond option\n[3] Other\n\n↑↓ select  1-3 / ↵ choose  ←/→/tab switch  esc cancel\n────────────────");
        let second = first
            .replace("→ [1] First", "[1] First")
            .replace("[2] Second", "→ [2] Second");
        let render = |text: &str, hidden: bool| {
            let mut grid = kaya_core::pty::screen::ScreenGrid::new(28, 100);
            let mode = if hidden { "\u{1b}[?25l" } else { "\u{1b}[?25h" };
            grid.feed(format!("{}\u{1b}[1;1H{mode}", text.replace('\n', "\r\n")).as_bytes());
            grid.observation_frame(std::time::Instant::now())
        };
        for (text, expected) in [(&first, "first"), (&second, "second")] {
            let frame = render(text, true);
            let (reason, focus) =
                super::raw_wait_prompt_details("kimi-code", "input", &frame, NONCE);
            assert_eq!(reason, "matched_hidden_panel");
            assert_eq!(serde_json::to_value(focus).unwrap(), expected);
            let reply = super::WaitPromptReply::Geometry {
                reason,
                rows: Some(frame.rows),
                cols: Some(frame.cols),
                focus,
            };
            assert_eq!(serde_json::to_value(reply).unwrap()["focus"], expected);
            assert_eq!(
                super::bound_wait_prompt_observation(
                    false,
                    reason,
                    Some((frame.rows, frame.cols)),
                    focus
                ),
                ("binding_changed", None, None)
            );
        }
        for text in [
            first.replace("[2] Second", "→ [2] Second"),
            first.replace("→ [1] First", "[1] First"),
            first.replace("First option", "other"),
            first.replace("esc cancel", "esc back"),
            first.replace("Choice   Submit", "Choice"),
            first.rsplit_once('\n').unwrap().0.to_string(),
            format!("{first}\nextra visible"),
            format!("{first}\n│ > composer │"),
            format!("{first}\n{second}"),
            first.replace("[2] Second", "[2] Second\n[2] Second"),
            first.replace(NONCE, &format!("{NONCE} {NONCE}")),
        ] {
            assert_eq!(
                super::raw_wait_prompt_details("kimi-code", "input", &render(&text, true), NONCE).1,
                None
            );
        }
        let frame = render(&first, true);
        for (agent, kind, nonce) in [
            ("codex", "input", NONCE),
            ("kimi-code", "permission", NONCE),
            ("kimi-code", "input", "g2w-ffffffffffffffff"),
        ] {
            assert_eq!(
                super::raw_wait_prompt_details(agent, kind, &frame, nonce).1,
                None
            );
        }
        assert_eq!(
            super::raw_wait_prompt_details("kimi-code", "input", &render(&first, false), NONCE).1,
            None
        );
    }
    #[test]
    fn kimi_fixture_question_proves_focus_with_hidden_terminal_cursor_and_complete_panel() {
        let panel = format!("────────────────\nquestion\n\nChoice   Submit\n\n? Choose {NONCE}?\n\n→ [1] First\nFirst option\n[2] Second\nSecond option\n[3] Other\n\n↑↓ select  1-3 / ↵ choose  ←/→/tab switch  esc cancel\n────────────────");
        let render = |text: &str, hide: bool| {
            let mut grid = kaya_core::pty::screen::ScreenGrid::new(28, 100);
            let mode = if hide { "\u{1b}[?25l" } else { "\u{1b}[?25h" };
            assert!(grid
                .feed(format!("{}\u{1b}[1;1H{mode}", text.replace('\n', "\r\n")).as_bytes())
                .is_none());
            grid.observation_frame(std::time::Instant::now())
        };
        let hidden = render(&panel, true);
        assert_eq!(hidden.cursor_hidden, Some(true));
        assert_eq!(hidden.cursor.row, 0);
        assert!(raw_wait_prompt_matches(
            "kimi-code",
            "input",
            &hidden,
            NONCE
        ));
        assert!(!raw_wait_prompt_matches(
            "kimi-code",
            "input",
            &render(&panel, false),
            NONCE
        ));
        assert!(!raw_wait_prompt_matches(
            "kimi-code",
            "input",
            &ScreenFrame::for_test(&panel, 0),
            NONCE
        ));
        for rejected in [
            panel.replace("esc cancel", "esc back to question"),
            panel.replace("[3] Other", "[3] Something else"),
            panel.replace("First option", "unrecognized row"),
            panel.replace("[3] Other", "→ [3] Other"),
            format!("{panel}\n│ > next input │"),
            format!("{panel}\nother live output"),
            panel.replacen("Choice   Submit", "Choice", 1),
        ] {
            assert!(!raw_wait_prompt_matches(
                "kimi-code",
                "input",
                &render(&rejected, true),
                NONCE
            ));
        }
        let missing_bottom = panel.rsplit_once('\n').unwrap().0;
        for (text, reason) in [
            (missing_bottom.to_owned(), "hidden_bottom_missing"),
            (
                format!("{missing_bottom}\ninvalid separator"),
                "hidden_bottom_shape_unproven",
            ),
            (
                format!("{panel}\nother visible row"),
                "hidden_trailing_visible",
            ),
        ] {
            assert_eq!(
                raw_wait_prompt_reason("kimi-code", "input", &render(&text, true), NONCE),
                reason
            );
        }
    }

    #[test]
    fn wait_prompt_diagnostic_distinguishes_missing_nonce_and_mismatched_focus() {
        let no_prompt = ScreenFrame::for_test("synthetic fixture output", 0);
        assert_eq!(
            raw_wait_prompt_reason("kimi-code", "input", &no_prompt, NONCE),
            "nonce_missing"
        );
        let question = format!("? Choose {NONCE}?\n[1] First\n[2] Second\n↑↓ select  esc cancel");
        assert_eq!(
            raw_wait_prompt_reason(
                "kimi-code",
                "input",
                &ScreenFrame::for_test(&question, 0),
                NONCE
            ),
            "focus_unproven"
        );
        let cursor_on_wrong_row = question.replace("[1] First", "→ [1] First");
        assert_eq!(
            raw_wait_prompt_reason(
                "kimi-code",
                "input",
                &ScreenFrame::for_test(&cursor_on_wrong_row, 0),
                NONCE
            ),
            "caret_unproven"
        );
    }
    #[test]
    fn raw_wait_prompt_proof_requires_nonce_explicit_options_and_focus() {
        let question = format!("question\n\n? Choose {NONCE}?\n\n→ [1] First\n[2] Second\n\n↑↓ select  1-2 / ⏎ choose  esc cancel");
        let frame = ScreenFrame::for_test_with_cursor(&question, 0, 4, 0);
        assert!(raw_wait_prompt_matches("kimi-code", "input", &frame, NONCE));
        assert!(!raw_wait_prompt_matches("codex", "input", &frame, NONCE));
        assert!(!raw_wait_prompt_matches(
            "kimi-code",
            "permission",
            &frame,
            NONCE
        ));
        assert!(!raw_wait_prompt_matches(
            "kimi-code",
            "input",
            &ScreenFrame::for_test(&question.replace('→', ""), 0),
            NONCE
        ));
        assert!(!raw_wait_prompt_matches(
            "kimi-code",
            "input",
            &ScreenFrame::for_test(&format!("{question}\n│ > │"), 0),
            NONCE
        ));
        assert!(!raw_wait_prompt_matches(
            "kimi-code",
            "input",
            &ScreenFrame::for_test(&format!("{question}\n{NONCE}"), 0),
            NONCE
        ));
    }
    #[test]
    fn historical_question_outside_current_cursor_region_is_not_proof() {
        let question = format!("question\n\n? Choose {NONCE}?\n\n→ [1] First\n[2] Second\n\n↑↓ select  1-2 / ⏎ choose  esc cancel");
        let stale = ScreenFrame::for_test_with_cursor(&question, 0, 0, 0);
        assert!(!raw_wait_prompt_matches(
            "kimi-code",
            "input",
            &stale,
            NONCE
        ));
    }
    #[test]
    fn permission_prompt_requires_exact_safe_command_and_reject_option() {
        let text = format!("▶ Run this command?\n\n$ printf kaya_fixture_{NONCE}\n\n▶ 1. Approve once\n2. Approve for this session\n3. Reject");
        let frame = ScreenFrame::for_test_with_cursor(&text, 0, 4, 0);
        assert!(raw_wait_prompt_matches(
            "kimi-code",
            "permission",
            &frame,
            NONCE
        ));
        assert!(!raw_wait_prompt_matches(
            "kimi-code",
            "permission",
            &ScreenFrame::for_test(&text.replace("3. Reject", "3. Approve"), 0),
            NONCE
        ));
        assert!(!raw_wait_prompt_matches(
            "kimi-code",
            "permission",
            &ScreenFrame::for_test(&text.replace("printf", "echo"), 0),
            NONCE
        ));
    }
}
