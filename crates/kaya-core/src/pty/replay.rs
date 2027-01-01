use std::panic::{catch_unwind, AssertUnwindSafe};

pub const REPLAY_SCROLLBACK_ROWS: usize = 2000;
pub const REPLAY_TEXT_CAP_BYTES: usize = 512 * 1024;
const REPLAY_MAX_ROWS: usize = 1000;
const REPLAY_MAX_COLS: usize = 1000;
const REPLAY_MAX_VISIBLE_CELLS: usize = 500_000;

pub fn replay_dimensions_supported(rows: u16, cols: u16) -> bool {
    let rows = usize::from(rows.max(1));
    let cols = usize::from(cols.max(1));
    rows <= REPLAY_MAX_ROWS
        && cols <= REPLAY_MAX_COLS
        && rows.saturating_mul(cols) <= REPLAY_MAX_VISIBLE_CELLS
}

pub struct ReplayProjection {
    pub text: String,
    pub degraded: bool,
}

pub(crate) struct ReplayProjector {
    parser: vt100::Parser,
    rows: u16,
    cols: u16,
    degraded: bool,
    pending_spaces: usize,
}

impl ReplayProjector {
    pub(crate) fn new(rows: u16, cols: u16) -> Self {
        let rows = rows.max(1);
        let cols = cols.max(1);
        Self {
            parser: vt100::Parser::new(rows, cols, REPLAY_SCROLLBACK_ROWS),
            rows,
            cols,
            degraded: false,
            pending_spaces: 0,
        }
    }

    fn process_raw(&mut self, bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return true;
        }
        let result = catch_unwind(AssertUnwindSafe(|| self.parser.process(bytes)));
        if result.is_err() {
            self.reset_after_panic();
            return false;
        }
        true
    }

    fn flush_pending_spaces(&mut self) {
        const SPACE_BUF: [u8; 256] = [b' '; 256];
        let mut remaining = std::mem::take(&mut self.pending_spaces);
        while remaining > 0 {
            let step = remaining.min(SPACE_BUF.len());
            if !self.process_raw(&SPACE_BUF[..step]) {
                break;
            }
            remaining -= step;
        }
    }

    pub(crate) fn feed(&mut self, chunk: &[u8]) {
        // Normalize full-width space padding terminated by CR (such as zsh
        // PROMPT_SP recorded on a wider terminal) before feeding vt100 so
        // narrow-width replay never soft-wraps padding spaces onto blank rows
        // or indents the following prompt on subsequent narrow->wide reflow.
        let mut i = 0;
        while i < chunk.len() {
            match chunk[i] {
                b' ' => {
                    let start = i;
                    while i < chunk.len() && chunk[i] == b' ' {
                        i += 1;
                    }
                    self.pending_spaces = self.pending_spaces.saturating_add(i - start);
                }
                b'\r' => {
                    if self.pending_spaces > 0 {
                        let (_, col) = self.parser.screen().cursor_position();
                        let remaining = usize::from(self.cols).saturating_sub(usize::from(col));
                        if col == 0 && self.pending_spaces >= usize::from(self.cols) {
                            self.pending_spaces = 0;
                            self.process_raw(b"\r");
                        } else if col > 0 && self.pending_spaces > remaining {
                            self.pending_spaces = 0;
                            self.process_raw(b"\r\n");
                        } else {
                            self.flush_pending_spaces();
                            self.process_raw(b"\r");
                        }
                    } else {
                        self.process_raw(b"\r");
                    }
                    i += 1;
                }
                _ => {
                    self.flush_pending_spaces();
                    let start = i;
                    while i < chunk.len() && chunk[i] != b' ' && chunk[i] != b'\r' {
                        i += 1;
                    }
                    self.process_raw(&chunk[start..i]);
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn set_size(&mut self, rows: u16, cols: u16) {
        self.flush_pending_spaces();
        self.rows = rows.max(1);
        self.cols = cols.max(1);
        let result = catch_unwind(AssertUnwindSafe(|| {
            self.parser.screen_mut().set_size(self.rows, self.cols);
        }));
        if result.is_err() {
            self.reset_after_panic();
        }
    }

    pub(crate) fn finish(mut self) -> ReplayProjection {
        self.flush_pending_spaces();
        let rendered = catch_unwind(AssertUnwindSafe(|| {
            self.parser
                .screen_mut()
                .set_scrollback(REPLAY_SCROLLBACK_ROWS);
            let scrollback = self.parser.screen().scrollback();
            let contents = self.parser.screen().contents();
            if scrollback == 0 {
                return contents;
            }

            let mut text = String::new();
            let mut first_row = true;
            let mut offset = scrollback;
            let mut overlap = 0;
            loop {
                if offset != scrollback {
                    self.parser.screen_mut().set_scrollback(offset);
                }
                let page = self.parser.screen().rows(0, self.cols).collect::<Vec<_>>();
                for row in page.into_iter().skip(overlap) {
                    if !first_row {
                        text.push('\n');
                    }
                    first_row = false;
                    text.push_str(&row);
                }
                if offset == 0 {
                    break;
                }
                let next = offset.saturating_sub(usize::from(self.rows));
                overlap = if next == 0 {
                    usize::from(self.rows) - offset
                } else {
                    0
                };
                offset = next;
            }
            while text.ends_with('\n') {
                text.pop();
            }
            text
        }));
        let text = match rendered {
            Ok(rendered) => rendered,
            Err(_) => {
                self.reset_after_panic();
                return ReplayProjection {
                    text: String::new(),
                    degraded: true,
                };
            }
        };
        let (text, trimmed) = bounded_tail(text);
        ReplayProjection {
            text,
            degraded: self.degraded || trimmed,
        }
    }

    fn reset_after_panic(&mut self) {
        self.degraded = true;
        self.pending_spaces = 0;
        self.parser = vt100::Parser::new(self.rows, self.cols, REPLAY_SCROLLBACK_ROWS);
    }
}

fn bounded_tail(mut text: String) -> (String, bool) {
    let mut trimmed = false;
    let row_count = text.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let row_cap = REPLAY_SCROLLBACK_ROWS;
    if row_count > row_cap {
        let drop_rows = row_count - row_cap;
        if let Some((newline, _)) = text.match_indices('\n').nth(drop_rows - 1) {
            text = text[newline + 1..].to_string();
        }
        trimmed = true;
    }
    if text.len() <= REPLAY_TEXT_CAP_BYTES {
        return (text, trimmed);
    }

    let tail_start = text.len() - REPLAY_TEXT_CAP_BYTES;
    let after_first_newline = text.as_bytes()[tail_start..]
        .iter()
        .position(|byte| *byte == b'\n')
        .map(|offset| tail_start + offset + 1)
        .unwrap_or(tail_start);
    let mut start = after_first_newline;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    (text[start..].to_string(), true)
}

pub fn project_scrollback<I, B>(rows: u16, cols: u16, chunks: I) -> ReplayProjection
where
    I: IntoIterator<Item = B>,
    B: AsRef<[u8]>,
{
    if !replay_dimensions_supported(rows, cols) {
        return ReplayProjection {
            text: String::new(),
            degraded: true,
        };
    }
    let mut projector = ReplayProjector::new(rows, cols);
    for chunk in chunks {
        projector.feed(chunk.as_ref());
    }
    projector.finish()
}

#[cfg(test)]
mod tests {
    use super::{
        project_scrollback, ReplayProjector, REPLAY_SCROLLBACK_ROWS, REPLAY_TEXT_CAP_BYTES,
    };

    #[test]
    fn renders_plain_text_and_preserves_scrollback_tail() {
        let lines = (0..2005)
            .map(|n| format!("line-{n}\r\n"))
            .collect::<Vec<_>>();
        let input = lines.join("");
        let out = project_scrollback(24, 80, [input.as_bytes()]);
        assert_eq!(out.text.lines().count(), REPLAY_SCROLLBACK_ROWS);
        assert_eq!(out.text.lines().next(), Some("line-5"));
        assert!(out.text.contains("line-2004"));
        assert!(!out.text.contains("line-4\n"));
        assert!(!out.text.contains('\u{1b}'));
        assert!(out.degraded);
    }

    #[test]
    fn scrollback_tail_boundary_at_exact_2000_vs_2001_rows() {
        let exact_2000 = (0..REPLAY_SCROLLBACK_ROWS)
            .map(|n| format!("line-{n}\r\n"))
            .collect::<String>();
        let out_2000 = project_scrollback(24, 80, [exact_2000.as_bytes()]);
        assert_eq!(out_2000.text.lines().count(), REPLAY_SCROLLBACK_ROWS);
        assert_eq!(out_2000.text.lines().next(), Some("line-0"));
        assert_eq!(out_2000.text.lines().last(), Some("line-1999"));
        assert!(!out_2000.degraded);

        let over_2001 = (0..=REPLAY_SCROLLBACK_ROWS)
            .map(|n| format!("line-{n}\r\n"))
            .collect::<String>();
        let out_2001 = project_scrollback(24, 80, [over_2001.as_bytes()]);
        assert_eq!(out_2001.text.lines().count(), REPLAY_SCROLLBACK_ROWS);
        assert_eq!(out_2001.text.lines().next(), Some("line-1"));
        assert_eq!(out_2001.text.lines().last(), Some("line-2000"));
        assert!(!out_2001.text.contains("line-0\n"));
        assert!(out_2001.degraded);
    }

    #[test]
    fn redraw_and_wide_char_panic_degrade_instead_of_unwinding() {
        let mut p = ReplayProjector::new(2, 4);
        p.feed("你".as_bytes());
        p.set_size(2, 1);
        p.feed(b"\x1b[K"); // vt100 #28
        p.feed(b"ok");
        let out = p.finish();
        assert!(out.degraded);
        assert!(out.text.contains("ok"));
    }

    #[test]
    fn utf8_chunks_and_control_queries_never_reach_output() {
        let out = project_scrollback(
            24,
            80,
            [
                &b"\x1b[31mold\x1b[0m\x1b[6n\x1b]11;?\x07"[..],
                "中文".as_bytes(),
            ],
        );
        assert_eq!(out.text, "old中文");
        assert!(!out.degraded);
    }

    #[test]
    fn alternate_screen_outputs_only_the_final_static_screen() {
        let out = project_scrollback(24, 80, [b"main\r\n\x1b[?1049hPANEL\x1b[?1049ldone"]);
        assert_eq!(out.text, "main\ndone");
        assert!(!out.text.contains("PANEL"));
        assert!(!out.degraded);
    }

    #[test]
    fn split_utf8_chunks_do_not_emit_replacement_characters() {
        let encoded = "中文".as_bytes();
        let out = project_scrollback(24, 80, [&encoded[..1], &encoded[1..4], &encoded[4..]]);
        assert_eq!(out.text, "中文");
        assert!(!out.text.contains('\u{fffd}'));
        assert!(!out.degraded);
    }

    #[test]
    fn over_cap_output_keeps_a_utf8_aligned_tail() {
        let input = format!("{}TAIL", "你".repeat(REPLAY_TEXT_CAP_BYTES / 3));
        let out = project_scrollback(24, 1000, [input.as_bytes()]);
        assert!(out.text.len() <= REPLAY_TEXT_CAP_BYTES);
        assert!(out.text.ends_with("TAIL"));
        assert_eq!(out.text.chars().next(), Some('你'));
        assert!(!out.text.contains('\u{fffd}'));
        assert!(out.degraded);
    }

    #[test]
    fn excessive_visible_grid_degrades_without_rendering_content() {
        let out = project_scrollback(1000, 1000, [b"x"]);
        assert_eq!(out.text, "");
        assert!(out.degraded);
    }

    #[test]
    fn zero_dimensions_are_clamped() {
        let out = project_scrollback(0, 0, [b"x"]);
        assert_eq!(out.text, "x");
        assert!(!out.degraded);
    }

    #[test]
    fn empty_input_is_empty_and_not_degraded() {
        let out = project_scrollback(24, 80, std::iter::empty::<&[u8]>());
        assert_eq!(out.text, "");
        assert!(!out.degraded);
    }

    #[test]
    fn zsh_prompt_sp_wider_than_replay_cols_does_not_indent_prompt_or_add_blank_rows() {
        let spaces_160 = " ".repeat(160);
        let log = format!(
            "\x1b[?2026h{spaces_160}\r\r\x1b]0;zsh\x07\r\x1b[0m\x1b[Jbogon% echo KAYA_RC3_TAB2_READY\r\nKAYA_RC3_TAB2_READY\r\n{spaces_160}\r\r\x1b]0;zsh\x07\r\x1b[0m\x1b[Jbogon% "
        );
        // Single-chunk replay at narrower Split width (cols=89 < recorded cols=160)
        let out = project_scrollback(44, 89, [log.as_bytes()]);
        assert_eq!(
            out.text,
            "bogon% echo KAYA_RC3_TAB2_READY\nKAYA_RC3_TAB2_READY\nbogon% "
        );
        assert!(!out.degraded);

        // Multi-chunk replay splitting right across the space run and trailing CR
        let bytes = log.as_bytes();
        let split_a = 100;
        let split_b = 168;
        let out_chunked = project_scrollback(
            44,
            89,
            [
                &bytes[..split_a],
                &bytes[split_a..split_b],
                &bytes[split_b..],
            ],
        );
        assert_eq!(out_chunked.text, out.text);
    }

    #[test]
    fn narrow_replay_never_concatenates_wrapped_trailing_spaces_onto_next_prompt() {
        for pad_len in [160usize, 220usize] {
            let spaces = " ".repeat(pad_len);
            let log = format!("partial{spaces}\rbogon% ");
            let out = project_scrollback(24, 89, [log.as_bytes()]);
            let lines: Vec<&str> = out.text.lines().collect();
            assert_eq!(lines, vec!["partial", "bogon% "]);
            assert!(!out.text.contains("    bogon%"));
        }
    }

    #[test]
    fn short_space_overwrite_before_cr_still_overwrites_same_line() {
        let out = project_scrollback(24, 80, [b"loading...   \rdone\x1b[K"]);
        assert_eq!(out.text, "done");
        assert!(!out.degraded);

        // Padding spaces filling up to the exact right edge (col + spaces == cols)
        // stays on the same line on CR rather than emitting a newline.
        let edge_pad = " ".repeat(70);
        let edge_log = format!("loading...{edge_pad}\rdone\x1b[K");
        let edge_out = project_scrollback(24, 80, [edge_log.as_bytes()]);
        assert_eq!(edge_out.text, "done");
        assert!(!edge_out.degraded);
    }
}
