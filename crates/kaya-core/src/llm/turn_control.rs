//! Turn control for the agent loop — governs when to transition from
//! tool-calling into final synthesis. Replaces the constant
//! `MAX_TOOL_STEPS=12` in the agent loop.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FinalSynthesisReason {
    BudgetReserved,
    SecondDenial,
    ToolCallCap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestMode {
    ToolPhase,
    FinalSynthesis(FinalSynthesisReason),
}

pub(crate) const MAX_TOOL_CALLS_PER_TURN: usize = 12;
pub(crate) const MAX_FINAL_SYNTHESIS_RETRIES: u8 = 1;
/// final 模式下 DSML 恢复执行的回合数(2026-08-20):一次性。
pub(crate) const MAX_FINAL_SALVAGE_ROUNDS: u8 = 1;

#[derive(Debug, Clone)]
pub(crate) struct TurnControl {
    max_base_requests: u32,
    request_count: u32,
    /// Cumulative denial rounds (never decremented within a turn).
    denial_rounds: u8,
    /// Once true, the final reason and both one-shot counters (empty
    /// retry + DSML salvage round) are frozen.
    final_entered: bool,
    final_reason: FinalSynthesisReason,
    tool_budget_remaining: usize,
    accepted_tool_calls: usize,
    final_retries_remaining: u8,
    /// final 模式下 DSML 泄露的恢复执行额度:进入 final 时置
    /// MAX_FINAL_SALVAGE_ROUNDS,用 `take_final_salvage_round` 消耗。
    final_salvage_rounds_remaining: u8,
}

// Round-117 Task 4: the public(crate) methods on TurnControl are part
// of the state-machine API. `agent.rs::run_chat_loop` uses
// `new` / `begin_request` / `accept_tool_calls` / `force_final` /
// `take_final_empty_retry`; the remaining inspection methods
// (`record_non_denial_round` / `denial_rounds`) are exercised by the
// unit tests in this module and are part of the documented API
// surface for future callers (e.g. an audit-replay tool that needs
// to inspect / replay denial history). Suppress dead-code warnings
// on the unused-inside-crate methods — they're not dead, just not
// called from run_chat_loop.
#[allow(dead_code)]
impl TurnControl {
    /// `0` → immediately FinalSynthesis(BudgetReserved); `1` → first request is
    /// FinalSynthesis; `>= 2` → requests 1..max_base_requests-1 are ToolPhase,
    /// request max_base_requests is FinalSynthesis(BudgetReserved).
    pub(crate) fn new(max_base_requests: u32) -> Self {
        let final_entered = max_base_requests == 0;
        Self {
            max_base_requests,
            request_count: 0,
            denial_rounds: 0,
            final_entered,
            final_reason: FinalSynthesisReason::BudgetReserved,
            tool_budget_remaining: MAX_TOOL_CALLS_PER_TURN,
            accepted_tool_calls: 0,
            final_retries_remaining: if final_entered { 1 } else { 0 },
            final_salvage_rounds_remaining: if final_entered {
                MAX_FINAL_SALVAGE_ROUNDS
            } else {
                0
            },
        }
    }

    /// Returns the RequestMode for the next request. Only advances the
    /// request counter when not already in FinalSynthesis — final retries
    /// do not consume the base-request budget.
    pub(crate) fn begin_request(&mut self) -> RequestMode {
        if self.final_entered {
            return RequestMode::FinalSynthesis(self.final_reason);
        }
        self.request_count += 1;
        if self.request_count >= self.max_base_requests {
            self.final_entered = true;
            self.final_reason = FinalSynthesisReason::BudgetReserved;
            self.final_retries_remaining = MAX_FINAL_SYNTHESIS_RETRIES;
            self.final_salvage_rounds_remaining = MAX_FINAL_SALVAGE_ROUNDS;
            return RequestMode::FinalSynthesis(FinalSynthesisReason::BudgetReserved);
        }
        RequestMode::ToolPhase
    }

    /// Non-mutating peek at the next request's mode (matches `begin_request`
    /// without advancing the counter).
    pub(crate) fn next_mode(&self) -> RequestMode {
        if self.final_entered {
            return RequestMode::FinalSynthesis(self.final_reason);
        }
        if self.request_count + 1 >= self.max_base_requests {
            return RequestMode::FinalSynthesis(FinalSynthesisReason::BudgetReserved);
        }
        RequestMode::ToolPhase
    }

    /// Record a denial round. Returns the cumulative count. The second
    /// cumulative denial forces FinalSynthesis(SecondDenial). No-op once
    /// final mode is entered.
    pub(crate) fn record_denial_round(&mut self) -> u8 {
        if self.final_entered {
            return self.denial_rounds;
        }
        self.denial_rounds = self.denial_rounds.saturating_add(1);
        if self.denial_rounds >= 2 {
            self.final_entered = true;
            self.final_reason = FinalSynthesisReason::SecondDenial;
            self.final_retries_remaining = MAX_FINAL_SYNTHESIS_RETRIES;
            self.final_salvage_rounds_remaining = MAX_FINAL_SALVAGE_ROUNDS;
        }
        self.denial_rounds
    }

    /// Record a non-denial round. Per spec, success/runtime errors do NOT
    /// reset the cumulative denial count — this is an intentional no-op.
    pub(crate) fn record_non_denial_round(&mut self) {}

    pub(crate) fn denial_rounds(&self) -> u8 {
        self.denial_rounds
    }

    /// Accept a tool-call request. Returns the accepted count (capped at
    /// remaining budget up to MAX_TOOL_CALLS_PER_TURN). Forces
    /// FinalSynthesis(ToolCallCap) when any calls are dropped or the cap
    /// is reached.
    pub(crate) fn accept_tool_calls(&mut self, requested: usize) -> usize {
        if requested == 0 || self.final_entered {
            return 0;
        }
        let remaining = self.tool_budget_remaining;
        let accepted = remaining.min(requested);
        let dropped = requested > remaining;
        self.tool_budget_remaining -= accepted;
        self.accepted_tool_calls += accepted;
        if dropped || self.tool_budget_remaining == 0 {
            self.final_entered = true;
            self.final_reason = FinalSynthesisReason::ToolCallCap;
            self.final_retries_remaining = MAX_FINAL_SYNTHESIS_RETRIES;
            self.final_salvage_rounds_remaining = MAX_FINAL_SALVAGE_ROUNDS;
        }
        accepted
    }

    pub(crate) fn accepted_tool_calls(&self) -> usize {
        self.accepted_tool_calls
    }

    /// Force FinalSynthesis with the given reason. Idempotent: once entered,
    /// reason and retry counter are frozen — subsequent calls are no-ops.
    pub(crate) fn force_final(&mut self, reason: FinalSynthesisReason) {
        if self.final_entered {
            return;
        }
        self.final_entered = true;
        self.final_reason = reason;
        self.final_retries_remaining = MAX_FINAL_SYNTHESIS_RETRIES;
        self.final_salvage_rounds_remaining = MAX_FINAL_SALVAGE_ROUNDS;
    }

    /// Consume the single empty/tool-only final-synthesis retry. Returns
    /// true exactly once after entering FinalSynthesis; false thereafter
    /// or before entry.
    pub(crate) fn take_final_empty_retry(&mut self) -> bool {
        if !self.final_entered || self.final_retries_remaining == 0 {
            return false;
        }
        self.final_retries_remaining = 0;
        true
    }

    /// Consume the one-shot final-mode DSML salvage round (2026-08-20).
    /// Returns true exactly once after entering FinalSynthesis.
    ///
    /// 背景:final synthesis 请求带 `tools: []`,但模型仍可能把工具调用
    /// 以 DSML 文本形式泄露出来(实测:终端驾驶 turn 打满预算后,模型
    /// 想补发的 terminal_write(enter) 被旧逻辑直接丢弃,指令滞留对方
    /// 输入框,chat 对 tab 的感知中断)。给一次性恢复执行额度,恢复的
    /// 调用走正常工具路径(各工具自带 policy/safety gate),执行完 loop
    /// 继续、下一轮仍是 final synthesis;再泄露则丢弃并告警。
    pub(crate) fn take_final_salvage_round(&mut self) -> bool {
        if !self.final_entered || self.final_salvage_rounds_remaining == 0 {
            return false;
        }
        self.final_salvage_rounds_remaining = 0;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget() -> RequestMode {
        RequestMode::FinalSynthesis(FinalSynthesisReason::BudgetReserved)
    }

    fn second_denial() -> RequestMode {
        RequestMode::FinalSynthesis(FinalSynthesisReason::SecondDenial)
    }

    fn tool_cap() -> RequestMode {
        RequestMode::FinalSynthesis(FinalSynthesisReason::ToolCallCap)
    }

    // Case 1 — calls 1..max_base_requests-1 are ToolPhase; request
    // max_base_requests is FinalSynthesis(BudgetReserved).
    #[test]
    fn case1_max_base_requests_12_transitions_at_12() {
        let mut tc = TurnControl::new(12);
        for _ in 0..11 {
            assert_eq!(tc.begin_request(), RequestMode::ToolPhase);
            tc.record_non_denial_round();
        }
        assert_eq!(tc.begin_request(), budget());
    }

    // Case 2 — second cumulative denial forces FinalSynthesis; non-denial
    // rounds do NOT reset the cumulative count.
    #[test]
    fn case2_second_denial_forces_final() {
        let mut tc = TurnControl::new(12);
        assert_eq!(tc.begin_request(), RequestMode::ToolPhase);
        assert_eq!(tc.record_denial_round(), 1);
        assert_eq!(tc.begin_request(), RequestMode::ToolPhase);
        assert_eq!(tc.record_denial_round(), 2);
        assert_eq!(tc.begin_request(), second_denial());
        // Non-denial round must not reset cumulative count.
        tc.record_non_denial_round();
        assert_eq!(tc.denial_rounds(), 2);
        assert_eq!(tc.begin_request(), second_denial());
    }

    // Direct regression test: first denial → non-denial round →
    // denial_rounds still 1 → second denial forces final.
    #[test]
    fn denial_rounds_persist_through_non_denial_rounds() {
        let mut tc = TurnControl::new(12);
        assert_eq!(tc.begin_request(), RequestMode::ToolPhase);
        assert_eq!(tc.record_denial_round(), 1);
        assert_eq!(tc.denial_rounds(), 1);
        tc.record_non_denial_round();
        assert_eq!(tc.denial_rounds(), 1); // not reset
        assert_eq!(tc.begin_request(), RequestMode::ToolPhase);
        assert_eq!(tc.record_denial_round(), 2);
        assert_eq!(tc.begin_request(), second_denial());
    }

    // Case 3 — accept_tool_calls returns the remaining prefix up to 12,
    // accumulates, and forces FinalSynthesis(ToolCallCap) when the cap is
    // reached or any calls are dropped.
    #[test]
    fn case3_cap_and_force_final() {
        let mut tc = TurnControl::new(12);
        assert_eq!(tc.accept_tool_calls(5), 5);
        assert_eq!(tc.accept_tool_calls(8), 7); // 7 remaining, 1 dropped
        assert_eq!(tc.accepted_tool_calls(), 12);
        assert_eq!(tc.accept_tool_calls(3), 0); // already final
        assert_eq!(tc.begin_request(), tool_cap());
    }

    #[test]
    fn case3b_drops_some_forces_final() {
        let mut tc = TurnControl::new(12);
        assert_eq!(tc.accept_tool_calls(15), 12);
        assert_eq!(tc.accepted_tool_calls(), 12);
        assert_eq!(tc.begin_request(), tool_cap());
    }

    // Case 4 — final mode is irreversible.
    #[test]
    fn case4_final_irreversible() {
        let mut tc = TurnControl::new(12);
        tc.record_denial_round();
        tc.record_denial_round();
        assert_eq!(tc.begin_request(), second_denial());
        tc.record_non_denial_round();
        tc.record_denial_round();
        assert_eq!(tc.begin_request(), second_denial());
    }

    // Case 5 — exactly one empty/tool-only final retry may be taken.
    #[test]
    fn case5_one_final_retry() {
        let mut tc = TurnControl::new(3);
        tc.record_denial_round();
        tc.record_denial_round();
        assert_eq!(tc.begin_request(), second_denial());
        assert!(tc.take_final_empty_retry());
        assert!(!tc.take_final_empty_retry());
    }

    // Case 6 — max_base_requests=0 means final immediately.
    #[test]
    fn case6_zero_immediately_final() {
        let mut tc = TurnControl::new(0);
        assert_eq!(tc.begin_request(), budget());
        tc.record_non_denial_round();
        assert_eq!(tc.begin_request(), budget());
    }

    // Case 7 — max_base_requests=1 means the first request is FinalSynthesis.
    #[test]
    fn case7_one_first_is_final() {
        let mut tc = TurnControl::new(1);
        assert_eq!(tc.begin_request(), budget());
    }

    // Case 8 — force_final precedence and irreversibility: subsequent
    // force_final calls do not overwrite reason or refresh retries.
    #[test]
    fn case8_force_final_irreversible() {
        let mut tc = TurnControl::new(12);
        assert_eq!(tc.begin_request(), RequestMode::ToolPhase);
        tc.force_final(FinalSynthesisReason::ToolCallCap);
        assert_eq!(tc.begin_request(), tool_cap());
        tc.force_final(FinalSynthesisReason::BudgetReserved);
        assert_eq!(tc.begin_request(), tool_cap()); // reason frozen
    }

    #[test]
    fn force_final_does_not_refresh_retries_after_final_entered() {
        let mut tc = TurnControl::new(12);
        tc.record_denial_round();
        tc.record_denial_round();
        assert!(tc.take_final_empty_retry());
        assert!(!tc.take_final_empty_retry());
        tc.force_final(FinalSynthesisReason::ToolCallCap);
        assert!(!tc.take_final_empty_retry());
    }

    #[test]
    fn begin_request_does_not_increment_on_final_retries() {
        let mut tc = TurnControl::new(3);
        assert_eq!(tc.begin_request(), RequestMode::ToolPhase);
        assert_eq!(tc.begin_request(), RequestMode::ToolPhase);
        assert_eq!(tc.begin_request(), budget());
        for _ in 0..5 {
            assert_eq!(tc.begin_request(), budget());
            assert_eq!(tc.next_mode(), budget());
        }
    }

    #[test]
    fn next_mode_takes_shared_ref() {
        let tc = TurnControl::new(5);
        let _ = tc.next_mode();
        let _ = tc.next_mode(); // multiple calls without mut
    }

    #[test]
    fn accepted_tool_calls_accumulates() {
        let mut tc = TurnControl::new(12);
        assert_eq!(tc.accepted_tool_calls(), 0);
        assert_eq!(tc.accept_tool_calls(3), 3);
        assert_eq!(tc.accept_tool_calls(5), 5);
        assert_eq!(tc.accepted_tool_calls(), 8);
        assert_eq!(tc.accept_tool_calls(20), 4); // cap reached → forces final
        assert_eq!(tc.accepted_tool_calls(), 12);
    }

    // 2026-08-20: final 模式 DSML 恢复执行额度 —— 一次性,且只在 final
    // 模式可用;四种进入 final 的路径都给额度。
    #[test]
    fn salvage_round_available_once_in_final_mode() {
        let mut tc = TurnControl::new(3);
        // tool phase 不可用
        assert!(!tc.take_final_salvage_round());
        tc.record_denial_round();
        tc.record_denial_round(); // 第二次 denial → final
        assert!(tc.take_final_salvage_round());
        assert!(!tc.take_final_salvage_round(), "一次性,用完即止");
    }

    #[test]
    fn salvage_round_armed_by_every_final_entry_path() {
        // BudgetReserved(begin_request 自然到达)
        let mut tc = TurnControl::new(2);
        assert_eq!(tc.begin_request(), RequestMode::ToolPhase);
        assert_eq!(tc.begin_request(), budget());
        assert!(tc.take_final_salvage_round());

        // ToolCallCap
        let mut tc = TurnControl::new(12);
        tc.accept_tool_calls(12);
        assert!(tc.take_final_salvage_round());

        // force_final
        let mut tc = TurnControl::new(12);
        tc.force_final(FinalSynthesisReason::ToolCallCap);
        assert!(tc.take_final_salvage_round());

        // new(0) 立即 final
        let mut tc = TurnControl::new(0);
        assert!(tc.take_final_salvage_round());
    }

    #[test]
    fn salvage_round_not_rearmed_by_force_final_after_entry() {
        // 与 empty-retry 同款冻结语义:进 final 后 force_final 不再补额度。
        let mut tc = TurnControl::new(12);
        tc.record_denial_round();
        tc.record_denial_round();
        assert!(tc.take_final_salvage_round());
        tc.force_final(FinalSynthesisReason::ToolCallCap);
        assert!(!tc.take_final_salvage_round());
    }
}
