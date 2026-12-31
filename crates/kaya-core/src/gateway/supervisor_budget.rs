//! Supervisor 的网关出站预算，只接收可信上界与协议化用量。

use std::sync::{Arc, Mutex};

use crate::gateway::usage_parse::{ParsedUsage, StreamUsageEvidence};

pub const SUPERVISOR_CONTEXT_BYTES: usize = 16 * 1024;

/// 全部 Supervisor 调用共享同一进程单调时钟基准。
pub fn monotonic_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SupervisorBudgetLimits {
    pub max_tokens: u64,
    pub max_nanousd: u64,
    pub max_input_per_attempt: u64,
    pub max_output_per_attempt: u64,
    pub input_nanousd_per_token: u64,
    pub output_nanousd_per_token: u64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SupervisorSpend {
    pub tokens: u64,
    pub nanousd: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupervisorBudgetError {
    Invalid,
    Busy,
    Contended,
    NoTurn,
    Exhausted,
    Revoked,
    Measurement,
}

#[derive(Default)]
struct BudgetState {
    charged: SupervisorSpend,
    next_epoch: u64,
    active: Option<ActiveTurn>,
    revoked: bool,
}

#[derive(Clone)]
struct ActiveTurn {
    epoch: u64,
    expires_ms: u64,
    permit: Arc<dyn SupervisorPermit>,
}

/// 生产许可在来源锁内线性化单次同步 poll。实现不可跨 await 持锁。
pub trait SupervisorPermit: Send + Sync {
    fn is_current(&self) -> bool;
    fn with_current(&self, send: &mut dyn FnMut()) -> bool;
    /// 首跳已发起、等待上游响应头期间的轻量授权复核（不重复跑阻塞 OS 采样或受
    /// 2s 例行 watcher 更新竞态影响）；真正撤权、换 owner、关 Coding、改路由或
    /// 目标失效时必须返回 false。
    fn is_inflight_authorized(&self) -> bool {
        self.is_current()
    }
    /// 当 `is_current` / `with_current` 返回 false 时，区分“观测源/控制锁临时争用
    /// （可经有界退避重检）”与“真实撤权/目标变化（必须立即 fail-closed）”。
    /// 默认返回 false，保证未显式区分的 permit 仍严格立即撤权。
    fn is_transient_contention(&self) -> bool {
        false
    }
}

#[cfg(test)]
impl<F: Fn() -> bool + Send + Sync> SupervisorPermit for F {
    fn is_current(&self) -> bool {
        self()
    }
    fn with_current(&self, send: &mut dyn FnMut()) -> bool {
        if self.is_current() {
            send();
            true
        } else {
            false
        }
    }
}

fn permit_current(permit: &dyn SupervisorPermit) -> bool {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| permit.is_current())).unwrap_or(false)
}

fn permit_inflight_authorized(permit: &dyn SupervisorPermit) -> bool {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        permit.is_inflight_authorized()
    }))
    .unwrap_or(false)
}

fn permit_transient_contention(permit: &dyn SupervisorPermit) -> bool {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        permit.is_transient_contention()
    }))
    .unwrap_or(false)
}

/// 只绑定一次用户授权的账户。每次上游发送独立预留，未取得完整用量时保留上界。
pub struct SupervisorBudget {
    limits: SupervisorBudgetLimits,
    state: Mutex<BudgetState>,
}

pub struct SupervisorTurnBudget {
    budget: Arc<SupervisorBudget>,
    epoch: u64,
}

/// 网关入口捕获的回合代次。同一个 HTTP 请求的重试必须继续使用原代次。
pub struct SupervisorRequestBudget {
    budget: Arc<SupervisorBudget>,
    epoch: u64,
}

pub struct SupervisorAttempt {
    budget: Arc<SupervisorBudget>,
    input_upper: u64,
    output_upper: u64,
    charged: SupervisorSpend,
    observed: StreamUsageEvidence,
    settled: bool,
}

impl SupervisorBudgetLimits {
    fn charge(self, input: u64, output: u64) -> Option<SupervisorSpend> {
        Some(SupervisorSpend {
            tokens: input.checked_add(output)?,
            nanousd: input
                .checked_mul(self.input_nanousd_per_token)?
                .checked_add(output.checked_mul(self.output_nanousd_per_token)?)?,
        })
    }
}

impl SupervisorBudget {
    pub fn new(limits: SupervisorBudgetLimits) -> Result<Arc<Self>, SupervisorBudgetError> {
        if [
            limits.max_tokens,
            limits.max_nanousd,
            limits.max_input_per_attempt,
            limits.max_output_per_attempt,
            limits.input_nanousd_per_token,
            limits.output_nanousd_per_token,
        ]
        .contains(&0)
            || limits
                .charge(limits.max_input_per_attempt, limits.max_output_per_attempt)
                .is_none()
        {
            return Err(SupervisorBudgetError::Invalid);
        }
        Ok(Arc::new(Self {
            limits,
            state: Mutex::new(BudgetState::default()),
        }))
    }

    pub fn limits(&self) -> SupervisorBudgetLimits {
        self.limits
    }

    /// 已实测费用，加仍在途或无法取得完整用量的试次的费用上界。
    pub fn spent(&self) -> SupervisorSpend {
        self.state.lock().unwrap().charged
    }

    /// 后台选路先检查一次最大试次能否承担。实际发送仍须由原子预留授权。
    pub fn admits_upper_bound(&self) -> bool {
        let state = self.state.lock().unwrap();
        let upper = self.limits.charge(
            self.limits.max_input_per_attempt,
            self.limits.max_output_per_attempt,
        );
        !state.revoked
            && upper.is_some_and(|upper| {
                upper.tokens <= self.limits.max_tokens.saturating_sub(state.charged.tokens)
                    && upper.nanousd
                        <= self
                            .limits
                            .max_nanousd
                            .saturating_sub(state.charged.nanousd)
            })
    }

    pub fn begin_turn_checked(
        self: &Arc<Self>,
        now_ms: u64,
        expires_ms: u64,
        permit: Arc<dyn SupervisorPermit>,
    ) -> Result<SupervisorTurnBudget, SupervisorBudgetError> {
        let mut state = self.state.lock().unwrap();
        if state.revoked {
            return Err(SupervisorBudgetError::Revoked);
        }
        if state.active.is_some() {
            return Err(SupervisorBudgetError::Busy);
        }
        if now_ms >= expires_ms {
            return Err(SupervisorBudgetError::Invalid);
        }
        let epoch = state.next_epoch;
        state.next_epoch = epoch
            .checked_add(1)
            .ok_or(SupervisorBudgetError::Exhausted)?;
        state.active = Some(ActiveTurn {
            epoch,
            expires_ms,
            permit,
        });
        Ok(SupervisorTurnBudget {
            budget: self.clone(),
            epoch,
        })
    }

    #[cfg(test)]
    fn begin_turn(
        self: &Arc<Self>,
        now_ms: u64,
        expires_ms: u64,
    ) -> Result<SupervisorTurnBudget, SupervisorBudgetError> {
        self.begin_turn_checked(now_ms, expires_ms, Arc::new(|| true))
    }

    pub fn revoke(&self) {
        let mut state = self.state.lock().unwrap();
        state.revoked = true;
        state.active = None;
    }

    /// 回收 sidecar 的进程凭据时使在途试次失效，保留授权累计费用。
    pub(crate) fn close_turn(&self) {
        self.state.lock().unwrap().active = None;
    }

    pub fn request_at(
        self: &Arc<Self>,
        now_ms: u64,
    ) -> Result<SupervisorRequestBudget, SupervisorBudgetError> {
        self.request_with_clock(|| now_ms)
    }

    pub(crate) fn request_now(
        self: &Arc<Self>,
    ) -> Result<SupervisorRequestBudget, SupervisorBudgetError> {
        self.request_with_clock(monotonic_ms)
    }

    fn request_with_clock(
        self: &Arc<Self>,
        clock: impl Fn() -> u64,
    ) -> Result<SupervisorRequestBudget, SupervisorBudgetError> {
        let active = {
            let state = self.state.lock().unwrap();
            if state.revoked {
                return Err(SupervisorBudgetError::Revoked);
            }
            state
                .active
                .as_ref()
                .filter(|turn| clock() < turn.expires_ms)
                .cloned()
                .ok_or(SupervisorBudgetError::NoTurn)?
        };
        if !permit_current(active.permit.as_ref()) {
            return Err(if permit_transient_contention(active.permit.as_ref()) {
                SupervisorBudgetError::Contended
            } else {
                SupervisorBudgetError::Revoked
            });
        }
        let state = self.state.lock().unwrap();
        if state.revoked {
            return Err(SupervisorBudgetError::Revoked);
        }
        if state
            .active
            .as_ref()
            .is_none_or(|turn| turn.epoch != active.epoch || clock() >= turn.expires_ms)
        {
            return Err(SupervisorBudgetError::NoTurn);
        }
        Ok(SupervisorRequestBudget {
            budget: self.clone(),
            epoch: active.epoch,
        })
    }

    #[cfg(test)]
    fn reserve(
        self: &Arc<Self>,
        now_ms: u64,
        input_upper: u64,
        output_upper: u64,
    ) -> Result<SupervisorAttempt, SupervisorBudgetError> {
        self.request_at(now_ms)?
            .reserve_at(now_ms, input_upper, output_upper)
    }
}

impl SupervisorRequestBudget {
    /// permit 锁外校验，回合锁内复核后同步 poll；锁不跨 await。
    #[cfg(test)]
    pub(crate) fn poll_guarded<F: std::future::Future>(
        &self,
        cx: &mut std::task::Context<'_>,
        future: std::pin::Pin<&mut F>,
    ) -> std::task::Poll<Result<F::Output, SupervisorBudgetError>> {
        self.poll_guarded_step(cx, future, false)
    }

    /// 首次 poll（`already_polled == false`）在完整来源锁内线性化发送边界；
    /// 已经在途等待上游响应头时（`already_polled == true`）改走轻量授权复核，
    /// 避免 2s 例行 watcher 刷新误杀健康请求并白烧上界预算。
    pub(crate) fn poll_guarded_step<F: std::future::Future>(
        &self,
        cx: &mut std::task::Context<'_>,
        mut future: std::pin::Pin<&mut F>,
        already_polled: bool,
    ) -> std::task::Poll<Result<F::Output, SupervisorBudgetError>> {
        let active = {
            let state = self.budget.state.lock().unwrap();
            if state.revoked {
                return std::task::Poll::Ready(Err(SupervisorBudgetError::Revoked));
            }
            match state
                .active
                .as_ref()
                .filter(|turn| turn.epoch == self.epoch && monotonic_ms() < turn.expires_ms)
            {
                Some(turn) => turn.clone(),
                None => return std::task::Poll::Ready(Err(SupervisorBudgetError::NoTurn)),
            }
        };
        if already_polled {
            if !permit_inflight_authorized(active.permit.as_ref()) {
                return std::task::Poll::Ready(Err(SupervisorBudgetError::Revoked));
            }
            let state = self.budget.state.lock().unwrap();
            if state.revoked {
                return std::task::Poll::Ready(Err(SupervisorBudgetError::Revoked));
            }
            if state
                .active
                .as_ref()
                .is_none_or(|turn| turn.epoch != self.epoch || monotonic_ms() >= turn.expires_ms)
            {
                return std::task::Poll::Ready(Err(SupervisorBudgetError::NoTurn));
            }
            return future.as_mut().poll(cx).map(Ok);
        }
        let mut result = std::task::Poll::Ready(Err(SupervisorBudgetError::Revoked));
        let mut invoked = false;
        let mut send = || {
            invoked = true;
            let state = self.budget.state.lock().unwrap();
            if !state.revoked
                && state.active.as_ref().is_some_and(|turn| {
                    turn.epoch == self.epoch && monotonic_ms() < turn.expires_ms
                })
            {
                result = future.as_mut().poll(cx).map(Ok);
            }
        };
        let accepted = active.permit.with_current(&mut send);
        if !accepted && !invoked && permit_transient_contention(active.permit.as_ref()) {
            return std::task::Poll::Ready(Err(SupervisorBudgetError::Contended));
        }
        result
    }

    /// 只由网关发送边界调用。入参是当前实际试次的可信输入与输出上界。
    pub fn reserve_at(
        &self,
        now_ms: u64,
        input_upper: u64,
        output_upper: u64,
    ) -> Result<SupervisorAttempt, SupervisorBudgetError> {
        self.reserve_with_clock(|| now_ms, input_upper, output_upper)
    }

    pub(crate) fn reserve_now(
        &self,
        input_upper: u64,
        output_upper: u64,
    ) -> Result<SupervisorAttempt, SupervisorBudgetError> {
        self.reserve_with_clock(monotonic_ms, input_upper, output_upper)
    }

    fn reserve_with_clock(
        &self,
        clock: impl Fn() -> u64,
        input_upper: u64,
        output_upper: u64,
    ) -> Result<SupervisorAttempt, SupervisorBudgetError> {
        let active = {
            let state = self.budget.state.lock().unwrap();
            if state.revoked {
                return Err(SupervisorBudgetError::Revoked);
            }
            state
                .active
                .as_ref()
                .filter(|turn| turn.epoch == self.epoch && clock() < turn.expires_ms)
                .cloned()
                .ok_or(SupervisorBudgetError::NoTurn)?
        };
        if !permit_current(active.permit.as_ref()) {
            return Err(if permit_transient_contention(active.permit.as_ref()) {
                SupervisorBudgetError::Contended
            } else {
                SupervisorBudgetError::Revoked
            });
        }
        let limits = self.budget.limits;
        if input_upper == 0
            || output_upper == 0
            || input_upper > limits.max_input_per_attempt
            || output_upper > limits.max_output_per_attempt
        {
            return Err(SupervisorBudgetError::Invalid);
        }
        let charged = limits
            .charge(input_upper, output_upper)
            .ok_or(SupervisorBudgetError::Invalid)?;
        let mut state = self.budget.state.lock().unwrap();
        if state.revoked {
            return Err(SupervisorBudgetError::Revoked);
        }
        if state
            .active
            .as_ref()
            .is_none_or(|turn| turn.epoch != self.epoch || clock() >= turn.expires_ms)
        {
            return Err(SupervisorBudgetError::NoTurn);
        }
        let tokens = state
            .charged
            .tokens
            .checked_add(charged.tokens)
            .ok_or(SupervisorBudgetError::Exhausted)?;
        let nanousd = state
            .charged
            .nanousd
            .checked_add(charged.nanousd)
            .ok_or(SupervisorBudgetError::Exhausted)?;
        if tokens > limits.max_tokens || nanousd > limits.max_nanousd {
            return Err(SupervisorBudgetError::Exhausted);
        }
        state.charged = SupervisorSpend { tokens, nanousd };
        Ok(SupervisorAttempt {
            budget: self.budget.clone(),
            input_upper,
            output_upper,
            charged,
            observed: StreamUsageEvidence::default(),
            settled: false,
        })
    }
}

impl Drop for SupervisorTurnBudget {
    fn drop(&mut self) {
        let mut state = self.budget.state.lock().unwrap();
        if state
            .active
            .as_ref()
            .is_some_and(|turn| turn.epoch == self.epoch)
        {
            state.active = None;
        }
    }
}

impl SupervisorAttempt {
    /// 仅在发送 future 一次也未被 poll 时允许返还预留。
    pub(crate) fn release_unsent(mut self) {
        let mut state = self.budget.state.lock().unwrap();
        state.refund(self.charged);
        self.settled = true;
    }

    /// 预推理单次重试（首个 OAuth 401 刷新重放或首个 400 usage 去注入重试）耗尽首跳预留，
    /// 保留本跳全额上界计费、不退费也不提前吊销预算，确保后续试次重新走 `reserve_now`。
    pub(crate) fn consume_without_revoke(mut self) {
        self.settled = true;
    }

    pub(super) fn observe_usage(&mut self, evidence: StreamUsageEvidence, incomplete: bool) {
        self.observed = evidence;
        let cached_is_subset = evidence.cached_is_subset();
        let (usage, consistent) = evidence.bounds();
        let overage = usage
            .prompt_tokens
            .max(usage.cached_input_tokens)
            .is_some_and(|input| input > self.input_upper)
            || usage
                .completion_tokens
                .max(usage.reasoning_tokens)
                .is_some_and(|output| output > self.output_upper)
            || usage
                .total_tokens
                .is_some_and(|total| total > self.charged.tokens);
        if incomplete || !consistent || overage {
            self.budget.revoke();
        }
        let _ = cached_is_subset;
    }

    fn conservative_charge(&self, usage: ParsedUsage) -> SupervisorSpend {
        let limits = self.budget.limits;
        let input = usage
            .prompt_tokens
            .max(usage.cached_input_tokens)
            .unwrap_or(0);
        let output = usage
            .completion_tokens
            .max(usage.reasoning_tokens)
            .unwrap_or(0);
        let total = usage.total_tokens.unwrap_or(0);
        let cost = |input: u64, output: u64| {
            input
                .saturating_mul(limits.input_nanousd_per_token)
                .saturating_add(output.saturating_mul(limits.output_nanousd_per_token))
        };
        let bounded_input = input.max(self.input_upper);
        let bounded_output = output.max(self.output_upper);
        let unknown = total.saturating_sub(input.saturating_add(output));
        // 保留各侧的预留上界；总量里无法归属的部分按较高的单价核算。
        let total_cost = cost(input, output).saturating_add(
            unknown.saturating_mul(
                limits
                    .input_nanousd_per_token
                    .max(limits.output_nanousd_per_token),
            ),
        );
        SupervisorSpend {
            tokens: bounded_input.saturating_add(bounded_output).max(total),
            nanousd: cost(bounded_input, bounded_output).max(total_cost),
        }
    }

    fn settle_observed(&mut self, complete: bool) -> Result<(), SupervisorBudgetError> {
        let cached_is_subset = self.observed.cached_is_subset();
        let (usage, consistent) = self.observed.bounds();
        let mut state = self.budget.state.lock().unwrap();
        let refundable = usage
            .exact_sides_with(cached_is_subset)
            .filter(|&(input, output)| {
                complete && consistent && input <= self.input_upper && output <= self.output_upper
            })
            .and_then(|(input, output)| self.budget.limits.charge(input, output));
        if let Some(actual) = refundable {
            state.refund(SupervisorSpend {
                tokens: self.charged.tokens - actual.tokens,
                nanousd: self.charged.nanousd - actual.nanousd,
            });
            self.settled = true;
            return Ok(());
        }
        let bounded = self.conservative_charge(usage);
        state.charged.tokens = state
            .charged
            .tokens
            .saturating_add(bounded.tokens - self.charged.tokens);
        state.charged.nanousd = state
            .charged
            .nanousd
            .saturating_add(bounded.nanousd - self.charged.nanousd);
        state.revoked = true;
        state.active = None;
        self.settled = true;
        Err(SupervisorBudgetError::Measurement)
    }

    /// 仅正向完整、逐项一致且在上界内的响应可退款。
    pub(crate) fn settle(mut self, complete: bool) -> Result<(), SupervisorBudgetError> {
        self.settle_observed(complete)
    }
}

impl BudgetState {
    fn refund(&mut self, refund: SupervisorSpend) {
        // 饱和后无法恢复真实累积值，后续已在途的退款不能把饱和值减小。
        if !self.revoked || self.charged.tokens != u64::MAX {
            self.charged.tokens -= refund.tokens;
        }
        if !self.revoked || self.charged.nanousd != u64::MAX {
            self.charged.nanousd -= refund.nanousd;
        }
    }
}

impl Drop for SupervisorAttempt {
    fn drop(&mut self) {
        if !self.settled {
            let _ = self.settle_observed(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::pipeline::Protocol;

    fn settle_test_attempt(
        mut attempt: SupervisorAttempt,
        input: u64,
        output: u64,
    ) -> Result<(), SupervisorBudgetError> {
        let mut evidence = StreamUsageEvidence::default();
        evidence.observe(
            &serde_json::json!({"prompt_tokens":input,"completion_tokens":output}),
            Protocol::OpenAiChat,
        );
        attempt.observe_usage(evidence, false);
        attempt.settle(true)
    }

    fn policy(max_tokens: u64, max_nanousd: u64) -> SupervisorBudgetLimits {
        SupervisorBudgetLimits {
            max_tokens,
            max_nanousd,
            max_input_per_attempt: 12,
            max_output_per_attempt: 8,
            input_nanousd_per_token: 2,
            output_nanousd_per_token: 3,
        }
    }

    #[test]
    fn each_attempt_reserves_first_and_refunds_only_known_usage() {
        let budget = SupervisorBudget::new(policy(18, 45)).unwrap();
        let _turn = budget.begin_turn(0, 100).unwrap();
        let first = budget.reserve(1, 6, 3).unwrap();
        assert_eq!(
            budget.spent(),
            SupervisorSpend {
                tokens: 9,
                nanousd: 21
            }
        );
        settle_test_attempt(first, 2, 1).unwrap();
        assert_eq!(
            budget.spent(),
            SupervisorSpend {
                tokens: 3,
                nanousd: 7
            }
        );
        drop(budget.reserve(3, 6, 3).unwrap());
        assert_eq!(
            budget.spent(),
            SupervisorSpend {
                tokens: 12,
                nanousd: 28
            }
        );
        assert!(matches!(
            budget.reserve(4, 6, 3),
            Err(SupervisorBudgetError::Revoked)
        ));
    }

    #[test]
    fn expiry_and_turn_closure_forbid_fresh_requests_before_next_valid_turn() {
        let budget = SupervisorBudget::new(policy(200, 500)).unwrap();
        assert!(matches!(
            budget.reserve(0, 3, 2),
            Err(SupervisorBudgetError::NoTurn)
        ));
        let first = budget.begin_turn(0, 100).unwrap();
        assert!(matches!(
            budget.begin_turn(1, 200),
            Err(SupervisorBudgetError::Busy)
        ));
        assert!(matches!(
            budget.reserve(100, 3, 2),
            Err(SupervisorBudgetError::NoTurn)
        ));
        drop(first);
        let _second = budget.begin_turn(101, 200).unwrap();
        budget.revoke();
        assert!(matches!(
            budget.reserve(102, 3, 2),
            Err(SupervisorBudgetError::Revoked)
        ));
        assert!(matches!(
            budget.begin_turn(102, 200),
            Err(SupervisorBudgetError::Revoked)
        ));
    }

    #[test]
    fn over_bound_settlement_permanently_closes_scope() {
        let budget = SupervisorBudget::new(policy(200, 500)).unwrap();
        let _turn = budget.begin_turn(0, 100).unwrap();
        let attempt = budget.reserve(1, 3, 2).unwrap();
        assert!(matches!(
            settle_test_attempt(attempt, 3, 3),
            Err(SupervisorBudgetError::Measurement)
        ));
        assert!(matches!(
            budget.reserve(2, 2, 2),
            Err(SupervisorBudgetError::Revoked)
        ));
        assert_eq!(
            budget.spent(),
            SupervisorSpend {
                tokens: 6,
                nanousd: 15
            }
        );
    }

    #[test]
    fn a_request_admitted_by_an_old_turn_cannot_spend_from_the_new_turn() {
        let budget = SupervisorBudget::new(policy(100, 300)).unwrap();
        let old = budget.begin_turn(0, 100).unwrap();
        let request = budget.request_at(1).unwrap();
        let _old_attempt = request.reserve_at(2, 2, 2).unwrap();
        drop(old);
        let _current = budget.begin_turn(3, 100).unwrap();
        assert!(matches!(
            request.reserve_at(4, 2, 2),
            Err(SupervisorBudgetError::NoTurn)
        ));
        assert_eq!(
            budget.spent(),
            SupervisorSpend {
                tokens: 4,
                nanousd: 10
            }
        );
        assert!(budget.request_at(4).unwrap().reserve_at(4, 2, 2).is_ok());
    }

    #[tokio::test]
    async fn revoke_after_reservation_prevents_send_future_poll() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let budget = SupervisorBudget::new(policy(200, 500)).unwrap();
        let now = monotonic_ms();
        let _turn = budget
            .begin_turn_checked(now, now + 60_000, Arc::new(|| true))
            .unwrap();
        let request = budget.request_at(now).unwrap();
        let attempt = request.reserve_at(now, 3, 2).unwrap();
        let polled = Arc::new(AtomicUsize::new(0));
        let counter = polled.clone();
        let mut send = Box::pin(std::future::poll_fn(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            std::task::Poll::Ready(())
        }));
        budget.revoke();
        let result = std::future::poll_fn(|cx| request.poll_guarded(cx, send.as_mut())).await;
        assert!(result.is_err());
        assert_eq!(polled.load(Ordering::SeqCst), 0);
        attempt.release_unsent();
        assert_eq!(budget.spent(), SupervisorSpend::default());
    }

    #[test]
    fn request_ticket_rechecks_live_permit_before_each_reservation() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let budget = SupervisorBudget::new(policy(200, 500)).unwrap();
        let allowed = Arc::new(AtomicBool::new(true));
        let check = allowed.clone();
        let _turn = budget
            .begin_turn_checked(0, 100, Arc::new(move || check.load(Ordering::SeqCst)))
            .unwrap();
        let request = budget.request_at(1).unwrap();
        allowed.store(false, Ordering::SeqCst);
        assert!(request.reserve_at(2, 3, 2).is_err());
        assert_eq!(budget.spent(), SupervisorSpend::default());
        assert!(budget.request_at(3).is_err());
    }

    #[tokio::test]
    async fn final_send_always_uses_authorizations_synchronized_commit() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct DeniedAtSend(AtomicBool);
        impl SupervisorPermit for DeniedAtSend {
            fn is_current(&self) -> bool {
                true
            }
            fn with_current(&self, _send: &mut dyn FnMut()) -> bool {
                self.0.store(true, Ordering::SeqCst);
                false
            }
        }
        let gate = Arc::new(DeniedAtSend(AtomicBool::new(false)));
        let now = monotonic_ms();
        let budget = SupervisorBudget::new(policy(200, 500)).unwrap();
        let _turn = budget
            .begin_turn_checked(now, now + 10_000, gate.clone())
            .unwrap();
        let request = budget.request_at(now).unwrap();
        let attempt = request.reserve_at(now, 3, 2).unwrap();
        let mut send = Box::pin(std::future::poll_fn(|_| -> std::task::Poll<()> {
            panic!("revoked source must prevent network future poll");
        }));
        assert!(
            std::future::poll_fn(|cx| request.poll_guarded(cx, send.as_mut()))
                .await
                .is_err()
        );
        assert!(gate.0.load(Ordering::SeqCst));
        attempt.release_unsent();
        assert_eq!(budget.spent(), SupervisorSpend::default());
    }

    #[tokio::test]
    async fn inflight_subsequent_poll_uses_lightweight_auth_and_still_aborts_on_revoke() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        struct SplitPermit {
            full_calls: AtomicUsize,
            inflight_calls: AtomicUsize,
            full_ok: AtomicBool,
            inflight_ok: AtomicBool,
        }
        impl SupervisorPermit for SplitPermit {
            fn is_current(&self) -> bool {
                self.full_ok.load(Ordering::SeqCst)
            }
            fn with_current(&self, send: &mut dyn FnMut()) -> bool {
                self.full_calls.fetch_add(1, Ordering::SeqCst);
                if !self.full_ok.load(Ordering::SeqCst) {
                    return false;
                }
                send();
                true
            }
            fn is_inflight_authorized(&self) -> bool {
                self.inflight_calls.fetch_add(1, Ordering::SeqCst);
                self.inflight_ok.load(Ordering::SeqCst)
            }
        }
        let permit = Arc::new(SplitPermit {
            full_calls: AtomicUsize::new(0),
            inflight_calls: AtomicUsize::new(0),
            full_ok: AtomicBool::new(true),
            inflight_ok: AtomicBool::new(true),
        });
        let now = monotonic_ms();
        let budget = SupervisorBudget::new(policy(200, 500)).unwrap();
        let _turn = budget
            .begin_turn_checked(now, now + 60_000, permit.clone())
            .unwrap();
        let request = budget.request_at(now).unwrap();
        let _attempt = request.reserve_at(now, 3, 2).unwrap();

        let mut step = 0usize;
        let permit_for_fut = permit.clone();
        let mut send = Box::pin(std::future::poll_fn(move |cx| {
            step += 1;
            if step == 1 {
                // 模拟 2s 例行 watcher 更新让 full 采样暂时不可用，但授权仍有效。
                permit_for_fut.full_ok.store(false, Ordering::SeqCst);
                cx.waker().wake_by_ref();
                std::task::Poll::Pending
            } else {
                std::task::Poll::Ready(42u32)
            }
        }));
        let mut polled = false;
        let res = std::future::poll_fn(|cx| {
            let p = request.poll_guarded_step(cx, send.as_mut(), polled);
            if !matches!(p, std::task::Poll::Ready(Err(_))) {
                polled = true;
            }
            p
        })
        .await;
        assert_eq!(res.unwrap(), 42);
        assert_eq!(permit.full_calls.load(Ordering::SeqCst), 1);
        assert_eq!(permit.inflight_calls.load(Ordering::SeqCst), 1);

        // 真正撤权仍必须在途立停。
        permit.inflight_ok.store(false, Ordering::SeqCst);
        let mut send2 = Box::pin(std::future::poll_fn(|_| -> std::task::Poll<u32> {
            panic!("revoked inflight permit must not poll");
        }));
        let res2 =
            std::future::poll_fn(|cx| request.poll_guarded_step(cx, send2.as_mut(), true)).await;
        assert!(res2.is_err());
    }

    #[test]
    fn concurrent_attempts_share_one_hard_limit() {
        let budget = SupervisorBudget::new(policy(10, 30)).unwrap();
        let _turn = budget.begin_turn(0, 100).unwrap();
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let budget = budget.clone();
                std::thread::spawn(move || budget.reserve(1, 3, 2).ok())
            })
            .collect();
        let admitted = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .flatten()
            .collect::<Vec<_>>();
        assert_eq!(admitted.len(), 2);
        assert_eq!(
            budget.spent(),
            SupervisorSpend {
                tokens: 10,
                nanousd: 24
            }
        );
    }

    #[tokio::test]
    async fn transient_contention_returns_contended_without_polling_and_recovers_while_real_revoke_returns_revoked(
    ) {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        struct ContendedPermit {
            current: AtomicBool,
            contended: AtomicBool,
        }
        impl SupervisorPermit for ContendedPermit {
            fn is_current(&self) -> bool {
                self.current.load(Ordering::SeqCst)
            }
            fn with_current(&self, send: &mut dyn FnMut()) -> bool {
                if !self.is_current() {
                    return false;
                }
                send();
                true
            }
            fn is_transient_contention(&self) -> bool {
                self.contended.load(Ordering::SeqCst)
            }
        }
        let permit = Arc::new(ContendedPermit {
            current: AtomicBool::new(false),
            contended: AtomicBool::new(true),
        });
        let now = monotonic_ms();
        let budget = SupervisorBudget::new(policy(200, 500)).unwrap();
        let _turn = budget
            .begin_turn_checked(now, now + 60_000, permit.clone())
            .unwrap();

        // request_at: transient contention -> Contended; real revoke -> Revoked
        assert_eq!(
            budget.request_at(now).err(),
            Some(SupervisorBudgetError::Contended)
        );
        permit.contended.store(false, Ordering::SeqCst);
        assert_eq!(
            budget.request_at(now).err(),
            Some(SupervisorBudgetError::Revoked)
        );

        // reserve_at & poll_guarded_step(false)
        permit.current.store(true, Ordering::SeqCst);
        let request = budget.request_at(now).unwrap();

        permit.current.store(false, Ordering::SeqCst);
        permit.contended.store(true, Ordering::SeqCst);
        assert_eq!(
            request.reserve_at(now, 3, 2).err(),
            Some(SupervisorBudgetError::Contended)
        );
        assert_eq!(budget.spent(), SupervisorSpend::default());

        permit.current.store(true, Ordering::SeqCst);
        let attempt = request.reserve_at(now, 3, 2).unwrap();

        let poll_count = Arc::new(AtomicUsize::new(0));
        let poll_counter = poll_count.clone();
        let mut send = Box::pin(std::future::poll_fn(move |_| {
            poll_counter.fetch_add(1, Ordering::SeqCst);
            std::task::Poll::Ready(99u32)
        }));

        permit.current.store(false, Ordering::SeqCst);
        permit.contended.store(true, Ordering::SeqCst);
        let contended_res =
            std::future::poll_fn(|cx| request.poll_guarded_step(cx, send.as_mut(), false)).await;
        assert_eq!(contended_res.err(), Some(SupervisorBudgetError::Contended));
        assert_eq!(poll_count.load(Ordering::SeqCst), 0);

        permit.current.store(true, Ordering::SeqCst);
        let ok_res =
            std::future::poll_fn(|cx| request.poll_guarded_step(cx, send.as_mut(), false)).await;
        assert_eq!(ok_res.ok(), Some(99u32));
        assert_eq!(poll_count.load(Ordering::SeqCst), 1);

        permit.current.store(false, Ordering::SeqCst);
        permit.contended.store(false, Ordering::SeqCst);
        let poll_count2 = Arc::new(AtomicUsize::new(0));
        let poll_counter2 = poll_count2.clone();
        let mut send2 = Box::pin(std::future::poll_fn(move |_| {
            poll_counter2.fetch_add(1, Ordering::SeqCst);
            std::task::Poll::Ready(1u32)
        }));
        let revoked_res =
            std::future::poll_fn(|cx| request.poll_guarded_step(cx, send2.as_mut(), false)).await;
        assert_eq!(revoked_res.err(), Some(SupervisorBudgetError::Revoked));
        assert_eq!(poll_count2.load(Ordering::SeqCst), 0);
        attempt.release_unsent();
    }
}
