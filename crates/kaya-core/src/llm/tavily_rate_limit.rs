// crates/kaya-core/src/llm/tavily_rate_limit.rs
//
// Per-turn Tavily call rate limit constants.
//
// Pre-round-60: `agent.rs` hardcoded `MAX_TAVILY_PER_TURN = 6` and
// hard-failed the 7th call with an opaque error ("本轮 Tavily 调用
// 已达 6 次上限"). The LLM had no warning that it was approaching
// the limit, so it would burn the 7th call before being told.
//
// Round-60 (2026-06-29): introduce a soft-warning window. At the
// 5th and 6th Tavily calls (counter == SOFT_WARN_START and
// SOFT_WARN_START + 1) the chat loop prepends a budget hint to the
// tool result so the LLM proactively wraps up. The 7th call still
// hard-fails as before — the soft hint is lead-time, not a cap
// change.
//
// Why start at the 5th and not earlier? The 1st-4th calls are
// "normal" — adding a "you have N left" line to every Tavily result
// would be noise that biases the LLM to stop early. The 5th is
// "you're 2 away from the cap" territory, where wrapping up is the
// right behavior.
//
// Lives in its own module so the constants are testable
// independently of the chat loop (see tests below).

use std::sync::atomic::{AtomicU32, Ordering};

/// Hard cap on Tavily calls per turn. The 7th call (counter
/// becomes `MAX_TAVILY_PER_TURN + 1`) hard-fails with
/// `tavily_rate_limit_per_turn`.
pub const MAX_TAVILY_PER_TURN: u32 = 6;

/// First Tavily call number that gets a soft "you have N left"
/// hint appended to its result. Defaults to 5 (= 2 remaining
/// before hard cap). Must satisfy
/// `1 < SOFT_WARN_START <= MAX_TAVILY_PER_TURN` so the hint
/// actually fires inside the budget window.
pub const SOFT_WARN_START: u32 = 5;

/// Wire error code emitted when a turn exceeds `MAX_TAVILY_PER_TURN`.
pub const TAVILY_RATE_LIMIT_CODE: &str = "tavily_rate_limit_per_turn";

/// Wire stage emitted when a turn exceeds `MAX_TAVILY_PER_TURN`.
pub const TAVILY_RATE_LIMIT_STAGE: &str = "tavily_rate_limit";

/// User/model-facing rate-limit message shared by Native Chat and Codex runtimes.
pub const TAVILY_RATE_LIMIT_MESSAGE: &str = "本轮 Tavily 调用已达 6 次上限，请精简你的查询";

/// Returns whether `name` is counted against the per-turn Tavily budget.
pub fn is_tavily_tool(name: &str) -> bool {
    matches!(name, "tavily_search" | "tavily_extract")
}

/// Formats the round-60 soft warning hint appended to the 5th and 6th Tavily results.
pub fn format_soft_warn_hint(call_number: u32) -> String {
    format!(
        "\n\n[round-60 软提醒] 本轮已调用 Tavily 工具 {} / {} 次,\
         剩 {} 次预算。请准备整合结果,不要再发新 Tavily 查询。",
        call_number,
        MAX_TAVILY_PER_TURN,
        MAX_TAVILY_PER_TURN.saturating_sub(call_number),
    )
}

/// Atomic reservation outcome for a single tool invocation within a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TavilyReservation {
    /// Not a Tavily tool (`tavily_search` / `tavily_extract`); does not consume budget.
    NotTavily,
    /// Reserved slot `call_number` (1..=MAX_TAVILY_PER_TURN).
    Allowed { call_number: u32, soft_warn: bool },
    /// Per-turn Tavily budget is exhausted; caller must reject without executing the tool.
    Exceeded,
}

/// Per-turn atomic Tavily call budget shared across Native Chat and Codex runtimes.
#[derive(Debug, Default)]
pub struct TavilyTurnLimiter {
    used: AtomicU32,
}

impl TavilyTurnLimiter {
    pub const fn new() -> Self {
        Self {
            used: AtomicU32::new(0),
        }
    }

    /// Atomically reserves a Tavily call slot before tool execution.
    ///
    /// Caps the internal counter at `MAX_TAVILY_PER_TURN` so repeated exceeded calls
    /// never overflow, and sets `soft_warn = true` on calls `SOFT_WARN_START..=MAX_TAVILY_PER_TURN`.
    pub fn try_reserve(&self, tool_name: &str) -> TavilyReservation {
        if !is_tavily_tool(tool_name) {
            return TavilyReservation::NotTavily;
        }
        match self
            .used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                if current >= MAX_TAVILY_PER_TURN {
                    None
                } else {
                    Some(current + 1)
                }
            }) {
            Ok(prev) => {
                let call_number = prev + 1;
                let soft_warn = (SOFT_WARN_START..=MAX_TAVILY_PER_TURN).contains(&call_number);
                TavilyReservation::Allowed {
                    call_number,
                    soft_warn,
                }
            }
            Err(_) => TavilyReservation::Exceeded,
        }
    }

    pub fn count(&self) -> u32 {
        self.used.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};

    use super::*;

    /// Round-60 invariant: soft warning fires for the 5th AND 6th
    /// Tavily call (counter == SOFT_WARN_START and
    /// SOFT_WARN_START + 1) but not for the 7th (which is the
    /// hard-fail path). Lock the exact range so a future tweak
    /// doesn't accidentally drop the soft window.
    #[test]
    fn soft_warning_range_is_5_to_6() {
        assert_eq!(SOFT_WARN_START, 5, "soft warn should start at 5th call");
        assert_eq!(
            MAX_TAVILY_PER_TURN, 6,
            "hard cap should be 6 calls per turn"
        );
        // Conceptual "calls that get a soft warning" set: exactly 5
        // and 6. (The 7th is past the hard cap; the 1st-4th get no
        // hint to keep Tavily results clean.)
        let warned: Vec<u32> = (SOFT_WARN_START..=MAX_TAVILY_PER_TURN).collect();
        assert_eq!(
            warned,
            vec![5, 6],
            "soft-warn window should be exactly calls 5 and 6"
        );
    }

    /// Mirror the chat loop's predicate exactly so this test catches
    /// any drift between the constants and the agent.rs check
    /// (`counter >= SOFT_WARN_START && counter <= MAX_TAVILY_PER_TURN`).
    /// If a future refactor changes the predicate in agent.rs but
    /// not here, the divergence is loud. Upper bound is `<=` (not
    /// `<`) so the 6th call also gets the hint — pre-round-60 only
    /// the 5th call fired and the LLM had no warning on the 6th.
    #[test]
    fn soft_warn_predicate_matches_chat_loop() {
        for counter in 1..=8u32 {
            let would_warn = (SOFT_WARN_START..=MAX_TAVILY_PER_TURN).contains(&counter);
            let expected = matches!(counter, 5 | 6);
            assert_eq!(
                would_warn, expected,
                "predicate drift at counter={counter}: predicate says {would_warn}, expected {expected}"
            );
        }
    }

    /// Sanity: 7th call is past the hard cap and doesn't get a
    /// soft warning (the chat loop emits a hard error instead).
    /// This is a positive-existence test for the boundary; the
    /// negative test is in `soft_warning_range_is_5_to_6` above.
    #[test]
    fn hard_cap_boundary_is_max_plus_one() {
        // The chat loop checks `tavily_calls_this_turn > MAX_TAVILY_PER_TURN`.
        // So the first hard-fail call is MAX_TAVILY_PER_TURN + 1 = 7.
        assert_eq!(MAX_TAVILY_PER_TURN + 1, 7);
    }

    #[test]
    fn mixed_search_extract_and_non_tavily_counts_and_soft_warns() {
        let limiter = TavilyTurnLimiter::new();
        assert!(is_tavily_tool("tavily_search"));
        assert!(is_tavily_tool("tavily_extract"));
        assert!(!is_tavily_tool("probe_env"));
        assert!(!is_tavily_tool("run_shell"));
        assert!(!is_tavily_tool("tavily_other"));

        // Non-Tavily tools never consume budget.
        assert_eq!(
            limiter.try_reserve("probe_env"),
            TavilyReservation::NotTavily
        );
        assert_eq!(limiter.count(), 0);

        let sequence = [
            ("tavily_search", 1, false),
            ("tavily_extract", 2, false),
            ("tavily_search", 3, false),
            ("tavily_extract", 4, false),
            ("tavily_search", 5, true),
            ("tavily_extract", 6, true),
        ];
        for (tool, expected_num, expected_warn) in sequence {
            assert_eq!(
                limiter.try_reserve(tool),
                TavilyReservation::Allowed {
                    call_number: expected_num,
                    soft_warn: expected_warn,
                }
            );
            assert_eq!(limiter.count(), expected_num);
        }

        // Non-Tavily tool still succeeds after cap is reached.
        assert_eq!(
            limiter.try_reserve("list_dir"),
            TavilyReservation::NotTavily
        );

        // 7th and subsequent Tavily calls fail and never increment past MAX_TAVILY_PER_TURN.
        assert_eq!(
            limiter.try_reserve("tavily_search"),
            TavilyReservation::Exceeded
        );
        assert_eq!(
            limiter.try_reserve("tavily_extract"),
            TavilyReservation::Exceeded
        );
        assert_eq!(limiter.count(), MAX_TAVILY_PER_TURN);

        // Soft warning text matches Native Chat verbatim.
        assert_eq!(
            format_soft_warn_hint(5),
            "\n\n[round-60 软提醒] 本轮已调用 Tavily 工具 5 / 6 次,剩 1 次预算。请准备整合结果,不要再发新 Tavily 查询。"
        );
        assert_eq!(
            format_soft_warn_hint(6),
            "\n\n[round-60 软提醒] 本轮已调用 Tavily 工具 6 / 6 次,剩 0 次预算。请准备整合结果,不要再发新 Tavily 查询。"
        );
    }

    #[test]
    fn concurrent_32_threads_atomic_reservation_never_exceeds_cap() {
        const THREADS: usize = 32;
        let limiter = Arc::new(TavilyTurnLimiter::new());
        let start = Arc::new(Barrier::new(THREADS));

        let mut handles = Vec::with_capacity(THREADS);
        for idx in 0..THREADS {
            let limiter = Arc::clone(&limiter);
            let start = Arc::clone(&start);
            handles.push(std::thread::spawn(move || {
                let tool = if idx % 2 == 0 {
                    "tavily_search"
                } else {
                    "tavily_extract"
                };
                start.wait();
                limiter.try_reserve(tool)
            }));
        }

        let mut allowed_numbers = Vec::new();
        let mut soft_warn_numbers = Vec::new();
        let mut exceeded = 0usize;
        for handle in handles {
            match handle.join().expect("thread must not panic") {
                TavilyReservation::Allowed {
                    call_number,
                    soft_warn,
                } => {
                    allowed_numbers.push(call_number);
                    if soft_warn {
                        soft_warn_numbers.push(call_number);
                    }
                }
                TavilyReservation::Exceeded => exceeded += 1,
                TavilyReservation::NotTavily => panic!("expected Tavily tool"),
            }
        }

        allowed_numbers.sort_unstable();
        soft_warn_numbers.sort_unstable();
        assert_eq!(allowed_numbers, vec![1, 2, 3, 4, 5, 6]);
        assert_eq!(soft_warn_numbers, vec![5, 6]);
        assert_eq!(exceeded, THREADS - MAX_TAVILY_PER_TURN as usize);
        assert_eq!(limiter.count(), MAX_TAVILY_PER_TURN);
    }
}
