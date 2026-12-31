// crates/kaya-core/src/llm/self_report.rs
//
// Detects when the LLM "self-reports" a tool call in its text/reasoning
// without actually emitting one. Round-60 (2026-06-29) found the LLM
// writing "Tavily 搜索结果确认了之前的结论" in its text while the
// `tool_calls` field was empty (debug log `s_8a6f2940/turn-3.json`).
// The user sees the LLM claim to have searched and trusts the answer
// even though nothing was actually fetched.
//
// The fix is two-layered:
//   1. The system prompt now only tells the LLM about Tavily when the
//      tools are actually registered (see `system_prompt::tavily_section`).
//      This is the primary fix — it removes the bait that caused the
//      hallucination.
//   2. As defense in depth, this module's `detect_tavily_self_report`
//      scans the assistant's text + reasoning for Tavily mentions
//      whenever the step's `tool_calls` vec is empty, and the agent
//      loop stashes the result in `ChatFinished.warnings` so the UI
//      can surface "模型声称查了 Tavily 但实际没调" if the LLM still
//      hallucinates (e.g. because the LLM provider's tool-call
//      instruction-following is weak even with the section absent).
//
// We use the term "self-report" (not "hallucination") because the
// detection is purely mechanical: the LLM wrote the words, but no
// tool call followed. The user-facing message in SettingsDebug /
// ChatFinished warning payload uses friendlier wording.

/// Regex-free substring check: does this content mention a Tavily
/// tool by name? We match the literal tool names (with backticks
/// optionally) rather than prose like "I searched" because prose
/// detection would have too many false positives ("I searched my
/// memory for the answer" → not actually a Tavily call).
///
/// The substrings are intentionally narrow:
///   - "tavily_search" / "tavily_extract" — the exact tool names
///   - "tavily" alone is too broad (could be a config name, error
///     string from a previous turn, etc.)
///   - "Tavily 搜索" / "Tavily 抓取" / "Tavily 综合" match the
///     Chinese prose Tavily uses in its own output AND in our
///     prompt's few-shot. The LLM is most likely to echo this
///     verbatim when hallucinating.
pub fn looks_like_tavily_mention(text: &str) -> bool {
    let needles = [
        "tavily_search",
        "tavily_extract",
        "Tavily 搜索",
        "Tavily 抓取",
        "Tavily 综合",
    ];
    needles.iter().any(|n| text.contains(n))
}

/// Run detection across an assistant step's text + reasoning. Returns
/// a `Some(message)` warning when:
///   - `tool_calls_was_empty` is true (no actual call was emitted)
///   - AND the LLM's prose mentions Tavily in either text or reasoning
///
/// The message is user-facing Chinese, suitable for display in a
/// chat-banner or audit warning. The reason we surface it as a
/// warning (vs an error) is that the LLM *might* have legitimately
/// gotten the info from training data (rare for 2026-06+ questions
/// but possible); the warning just asks the user to verify.
pub fn detect_tavily_self_report(
    text: &str,
    reasoning: &str,
    tool_calls_was_empty: bool,
) -> Option<String> {
    if !tool_calls_was_empty {
        return None;
    }
    if !looks_like_tavily_mention(text) && !looks_like_tavily_mention(reasoning) {
        return None;
    }
    Some(
        "模型在回答里提到查了 Tavily,但本轮实际没有调用 tavily_search / tavily_extract。\
         请核对答案,或在 Settings → 联网搜索里配 key 后重试。"
            .to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── looks_like_tavily_mention ─────────────────────────────────────

    #[test]
    fn matches_exact_tool_names() {
        assert!(looks_like_tavily_mention("I called tavily_search for this"));
        assert!(looks_like_tavily_mention(
            "`tavily_extract` returned nothing"
        ));
    }

    #[test]
    fn matches_chinese_prose_mentions() {
        // The exact phrases Tavily's own output uses (and that the
        // round-60 LLM hallucinated verbatim from s_8a6f2940/turn-3).
        assert!(looks_like_tavily_mention("Tavily 搜索结果确认了之前的结论"));
        assert!(looks_like_tavily_mention("Tavily 综合回答：... "));
        assert!(looks_like_tavily_mention("Tavily 抓取失败"));
    }

    #[test]
    fn does_not_match_unrelated_tavily() {
        // "tavily" alone is too broad — could be a config name like
        // "tavily_api_key" in a config dump.
        assert!(!looks_like_tavily_mention(
            "the tavily_api_key field is empty"
        ));
        // Settings UI label.
        assert!(!looks_like_tavily_mention("Settings → 联网搜索"));
        // Plain English "Tavily" by itself (e.g. "let me check Tavily")
        // — too noisy; if a future LLM says that without naming the
        // tool, it might still be a self-report, but we'd rather
        // miss this than false-positive on a sentence that mentions
        // Tavily the company / product.
        assert!(!looks_like_tavily_mention("Tavily is a search API"));
    }

    // ── detect_tavily_self_report ─────────────────────────────────────

    #[test]
    fn no_warning_when_tool_calls_were_made() {
        // Even if the LLM mentions Tavily, no warning if a real
        // tavily_search call was made. The mention is just a
        // follow-up description.
        let warning = detect_tavily_self_report(
            "I used tavily_search and found...",
            "running tavily_extract next",
            /* tool_calls_was_empty */ false,
        );
        assert!(warning.is_none());
    }

    #[test]
    fn no_warning_when_no_tavily_mention() {
        // The LLM is just answering normally without claiming
        // Tavily was used. Empty tool_calls is fine.
        let warning = detect_tavily_self_report(
            "Based on my training data, the latest version is 2026.6.10.",
            "The user asked about the version",
            /* tool_calls_was_empty */ true,
        );
        assert!(warning.is_none());
    }

    #[test]
    fn warning_when_text_mentions_tavily_without_call() {
        // This is the s_8a6f2940/turn-3 case. LLM wrote
        // "Tavily 搜索结果确认了之前的结论" but tool_calls was [].
        let warning = detect_tavily_self_report(
            "Tavily 搜索结果确认了之前的结论。**最新稳定版：2026.6.10**",
            "",
            /* tool_calls_was_empty */ true,
        );
        assert!(warning.is_some(), "expected self-report warning");
        let msg = warning.unwrap();
        assert!(msg.contains("Tavily"), "warning must mention Tavily: {msg}");
    }

    #[test]
    fn warning_when_reasoning_mentions_tavily_without_call() {
        // The LLM's reasoning trace (invisible to user) is also a
        // signal. If reasoning says "I called tavily_extract" but
        // no call was actually emitted, the user-facing text that
        // follows is suspect.
        let warning = detect_tavily_self_report(
            "The latest version is 2026.6.10.",
            "I just ran tavily_extract on the GitHub releases page",
            /* tool_calls_was_empty */ true,
        );
        assert!(warning.is_some());
    }

    #[test]
    fn warning_text_includes_user_actionable_hint() {
        // The warning must tell the user what to do — Settings
        // navigation hint, not just "warning: something went wrong".
        let warning = detect_tavily_self_report(
            "tavily_search said: 2026.6.10",
            "",
            /* tool_calls_was_empty */ true,
        );
        let msg = warning.expect("warning expected");
        assert!(
            msg.contains("Settings") || msg.contains("配 key"),
            "warning must include user-actionable hint (Settings or 配 key), got: {msg}"
        );
    }
}
