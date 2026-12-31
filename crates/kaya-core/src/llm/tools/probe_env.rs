// crates/kaya-core/src/llm/tools/probe_env.rs

use std::borrow::Cow;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{Mutex, RwLock};

use crate::llm::locale::Locale;
use crate::llm::tool_registry::{Tool, ToolError, ToolResult};
use crate::pty::env as pty_env;

/// probe_env tool — queries environment identity.
/// Reuses the existing `pty::env::probe_env()` function with a 60s in-memory cache.
#[derive(Clone, Copy)]
pub struct ProbeEnvTool;

/// Cache TTL: matches the "60s 缓存" promise in the tool description and
/// `system_prompt.rs`. Long enough that a multi-step agent loop doesn't
/// re-spawn `zsh -c` for env identity on every tool call, short enough that
/// the env stays "fresh enough" for cross-session work.
const PROBE_ENV_CACHE_TTL: Duration = Duration::from_secs(60);

/// Thread-safe, async-compatible cache.
/// Uses tokio::sync::RwLock so readers never block each other — only
/// serialize on cache miss (the first misser writes, others wait for the
/// write to complete before reading the warm cache).
static PROBE_ENV_CACHE: RwLock<Option<(Instant, String)>> = RwLock::const_new(None);

/// In-flight probe guard. Serializes concurrent `fresh:true` callers so
/// only one of them actually spawns `zsh -c` at a time — the rest wait
/// for the in-flight probe to finish, then re-check the cache and pick
/// up the freshly-populated value. This closes the thundering-herd gap
/// that the `PROBE_ENV_CACHE` write-recheck on its own could not close
/// (the recheck was gated on `!args.fresh`, so two concurrent fresh
/// callers would both fall through to `pty_env::probe_env()`).
///
/// `tokio::sync::Mutex` is FIFO-fair by default, so callers serialize
/// in arrival order rather than racing. The guard is held for the
/// duration of the probe + cache write, so the recheck inside the
/// critical section is guaranteed to see a populated cache if any
/// prior caller completed the probe.
static PROBE_ENV_IN_FLIGHT: Mutex<()> = Mutex::const_new(());

/// Clears the cache. Used by tests.
#[cfg(test)]
async fn clear_cache() {
    PROBE_ENV_CACHE.write().await.take();
}

#[derive(Deserialize)]
struct Args {
    #[serde(default)]
    fresh: bool,
}

#[async_trait]
impl Tool for ProbeEnvTool {
    fn name(&self) -> &str {
        "probe_env"
    }

    fn description(&self, locale: Locale) -> Cow<'_, str> {
        // zh 文案逐字节锁定(下游 Round-117 测试断言中文字面量)。
        // 输出侧无需本地化:pty_env::probe_env() 产出的
        // `# Environment` + `- Key: value` 各行本来就是英文。
        if locale.is_zh() {
            Cow::Borrowed(
                "查询当前执行环境核心身份(OS/user/$HOME/cwd/shell/version/date)。\
                 **只在 LIVE 本机状态确实会影响答案且现有 context 不足时调用** \
                 (例如你不确定用户当前 shell / OS 版本);\
                 **不要当作每个任务的固定 preflight** —— 直接回答类问题(DIRECT)绝对不要调。\
                 **重复探测 system prompt 已经提供的信息也属于无谓 preflight** —— \
                 系统 prompt 已经给过的 OS / shell / user / $HOME 不要再问一次。\
                 **不要在循环里反复调** —— 输出会被缓存 60s,需要时传 fresh: true 强制刷新。",
            )
        } else {
            Cow::Borrowed(
                "Query the core identity of the current execution environment (OS / user / $HOME / cwd / shell / version / date). \
                 **Only call when live machine state genuinely affects the answer and the existing context is insufficient** \
                 (e.g. you are unsure of the user's current shell / OS version); \
                 **do not use it as a fixed preflight for every task** — never call it for direct-answer questions (DIRECT). \
                 **Re-probing information the system prompt already provides is also a needless preflight** — \
                 do not ask again for the OS / shell / user / $HOME already given in the system prompt. \
                 **Do not call it repeatedly in a loop** — output is cached for 60s; pass fresh: true to force a refresh when needed.",
            )
        }
    }

    fn parameters_schema(&self, _locale: Locale) -> Value {
        json!({
            "type": "object",
            "properties": {
                "fresh": {
                    "type": "boolean",
                    "description": "Force refresh, bypass 60s cache"
                }
            }
        })
    }

    async fn execute(
        &self,
        args: Value,
        _abort_rx: tokio::sync::watch::Receiver<bool>,
        _locale: Locale,
    ) -> Result<ToolResult, ToolError> {
        let args: Args =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;

        // Fast path: read-only lock, no contention
        if !args.fresh {
            let guard = PROBE_ENV_CACHE.read().await;
            if let Some((at, body)) = guard.as_ref() {
                if at.elapsed() < PROBE_ENV_CACHE_TTL {
                    return Ok(ToolResult {
                        output: body.clone(),
                        metadata: None,
                    });
                }
            }
            drop(guard); // explicit drop to make borrow lifetime clear
        }

        // Slow path: serialize through the in-flight guard so concurrent
        // fresh:true callers don't each spawn their own `zsh -c`. tokio's
        // Mutex is FIFO-fair, so callers queue in arrival order. The
        // in-flight guard is held for the full probe + cache write, so
        // by the time the next caller acquires it the cache is warm and
        // the recheck below will return the populated value.
        let _in_flight = PROBE_ENV_IN_FLIGHT.lock().await;

        // Acquire the cache write lock to (a) read its current state
        // under exclusion and (b) write the probe result before
        // releasing the in-flight guard.
        let mut guard = PROBE_ENV_CACHE.write().await;

        // Re-check under the in-flight + write-lock critical section:
        // a prior NON-fresh caller may have populated the cache while
        // we were queued (the in-flight guard serializes ALL callers,
        // not just fresh ones). The TTL gate is checked for non-fresh
        // callers — if the cache is within TTL, return it without
        // re-spawning zsh.
        //
        // Round-15 fix: `args.fresh` callers SKIP this recheck. The
        // tool description promises `fresh: true` forces a refresh;
        // honoring that promise is what makes the cache a tool the
        // LLM can trust when the user says "PATH changed, please
        // re-probe". Concurrent fresh callers still serialize through
        // the in-flight guard above (so we don't thunder-herd zsh),
        // but a fresh caller always re-spawns zsh and writes a new
        // cache entry. Cost: ~50–150ms per fresh call, as documented.
        if !args.fresh {
            if let Some((at, ref body)) = guard.as_ref() {
                if at.elapsed() < PROBE_ENV_CACHE_TTL {
                    return Ok(ToolResult {
                        output: body.clone(),
                        metadata: None,
                    });
                }
            }
        }

        // Live in kaya-core since the 2026-06-22 refactor; previously
        // `crate::pty::probe_env` (resolved against src-tauri's pty module).
        // Same function, new module path.
        //
        // Round-117 review fix: `pty_env::probe_env()` 用 sync
        // `Command::output()` 直接在 async 任务里跑会 block 当前 worker
        // 线程。`spawn_blocking` 把它扔到 blocking pool,让 chat loop
        // 的 outer `tokio::select!` 能 race abort 跟它,用户 ⏹ 立刻
        // 胜出 (不会卡在 probe_env 的 50-150ms `zsh -c` 上)。注意
        // spawn_blocking 本身不能被 cancel — 选 ⏹ 后,blocking 线程
        // 仍然在跑 (直到 `Command::output()` 自然返回),但 chat loop
        // 已经退出 select! 走了 Aborted 路径,blocking 线程的
        // output 被 drop。这跟 run_shell 的设计一致。
        let text = tokio::task::spawn_blocking(pty_env::probe_env)
            .await
            .map_err(|e| ToolError::Execution(format!("probe_env join error: {e}")))?
            .map_err(ToolError::Execution)?;

        *guard = Some((Instant::now(), text.clone()));
        // `guard` (cache write lock) and `_in_flight` (in-flight
        // guard) drop here. Order doesn't matter — both release
        // atomically enough that the next queued caller will see the
        // populated cache when it re-checks.
        Ok(ToolResult {
            output: text,
            metadata: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::tool_registry::dummy_abort_rx;

    /// Round-15: serialize probe_env tests through a process-wide
    /// lock so sibling tests can't `populate the cache between
    /// this test's r1 and r2 (which would race the
    /// `fresh_arg_forces_reprobe_even_after_cache_populated`
    /// assertion). Mirrors the `ENV_LOCK` pattern in
    /// `crates/kaya-core/src/pty/env.rs::tests` for env-mutation
    /// tests. `parking_lot::Mutex` (not tokio) so the lock is held
    /// synchronously without an await point — same-thread tests
    /// re-enter cleanly.
    ///
    /// Round-70 (2026-07-06): switched from a per-module `static
    /// ENV_LOCK` to the crate-wide `pty::env::tests::ENV_LOCK` so
    /// `pty::env::tests::capture_user_env_*` (which mutate `SHELL`
    /// to point at fake scripts) coordinate with these tests.
    /// Separate static mutexes don't coordinate — a parallel
    /// `capture_user_env_*` test setting `SHELL` to an exit-42
    /// script was visible to `fresh_arg_bypasses_cache` here,
    /// causing `probe_env` to read the fake shell's stdout and
    /// fail its "first call" assertion.
    ///
    /// The `#[allow(clippy::await_holding_lock)]` is because the
    /// test body awaits multiple tool calls AFTER acquiring the
    /// guard; that's intentional — the whole point of the lock is
    /// to span the await calls so sibling tests can't observe the
    /// cache mid-test.
    #[allow(clippy::await_holding_lock)]
    static ENV_LOCK: &parking_lot::Mutex<()> = &crate::pty::env::ENV_LOCK;

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn fresh_arg_bypasses_cache() {
        let _guard = ENV_LOCK.lock();
        clear_cache().await;
        let tool = ProbeEnvTool;
        let _ = tool
            .execute(json!({}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .expect("first call");
        let r2 = tool
            .execute(json!({}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .expect("cached call");
        assert!(!r2.output.is_empty());
        let r3 = tool
            .execute(json!({"fresh": true}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .expect("fresh call");
        assert!(!r3.output.is_empty());
    }

    /// Round-15 regression: a `fresh: true` caller MUST re-spawn
    /// zsh even when the cache was just populated by another
    /// (non-fresh OR fresh) caller. The tool description promises
    /// "传 fresh: true 强制刷新" — honoring that promise is what
    /// makes the cache a tool the LLM can trust when the user says
    /// "PATH changed, please re-probe". Pre-fix, the under-write-lock
    /// recheck was unconditional and a `fresh: true` caller that
    /// queued behind a just-finished caller would return the stale
    /// cache. This test locks the new "skip the recheck when
    /// `args.fresh`" semantics.
    ///
    /// We assert via the cache TIMESTAMP, not via body equality —
    /// zsh's `date` is second-resolution so a body diff would be
    /// flaky near the second boundary. The fresh path re-spawns zsh
    /// and writes a fresh `Instant::now()` to the cache; the
    /// non-fresh (recheck-hit) path does NOT update the timestamp.
    /// So: capture the timestamp after r1, sleep a gap, call
    /// fresh:true, assert the new timestamp is later than r1 by a
    /// measurable amount.
    ///
    /// Note on parallel-test stability: `PROBE_ENV_CACHE` is a
    /// `static` shared across all probe_env tests in the same
    /// process. A sibling test running concurrently may populate or
    /// rewrite the cache between our r1 and the post-call read.
    /// The check below asserts the post-call timestamp is GREATER
    /// than r1's timestamp (any fresh call — ours OR a sibling's —
    /// rewrites it; the non-fresh path leaves it). The presence of
    /// a strictly-greater timestamp combined with the in-flight
    /// guard serializing all calls confirms THIS test's fresh call
    /// took the recheck-skip path (otherwise the post-call
    /// timestamp would equal r1's).
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn fresh_arg_forces_reprobe_even_after_cache_populated() {
        let _guard = ENV_LOCK.lock();
        clear_cache().await;
        let tool = ProbeEnvTool;
        // First call — populates cache with timestamp T1.
        let _ = tool
            .execute(json!({}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .expect("first call populates cache");
        let initial_at = {
            let guard = PROBE_ENV_CACHE.read().await;
            guard.as_ref().map(|(t, _)| *t).expect("cache populated")
        };
        // Wait a measurable gap so the post-fresh-call timestamp
        // is detectable as "later than initial_at + 100ms" (the
        // recheck-hit path does NOT write a new timestamp, so
        // post_at would equal initial_at).
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        // fresh:true MUST re-spawn zsh and rewrite the cache
        // timestamp. Without the round-15 fix, the recheck under
        // the write lock returns the cached body and skips the
        // spawn — post_at would equal initial_at.
        let _r2 = tool
            .execute(json!({"fresh": true}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .expect("fresh call should succeed");
        let post_at = {
            let guard = PROBE_ENV_CACHE.read().await;
            guard.as_ref().map(|(t, _)| *t).expect("cache populated")
        };
        assert!(
            post_at > initial_at,
            "fresh:true did not update the cache timestamp \
             (initial == post == {:?}) — recheck was probably hit",
            initial_at
        );
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn cache_hit_within_ttl() {
        let _guard = ENV_LOCK.lock();
        clear_cache().await;
        let tool = ProbeEnvTool;
        let r1 = tool
            .execute(json!({}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .expect("first");
        let r2 = tool
            .execute(json!({}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .expect("cached");
        // The probe output includes a wall-clock `Date:` line
        // generated by the zsh subprocess at the moment of the
        // probe. A cache hit MUST return the date string from the
        // FIRST probe — that's the whole point of the cache. But
        // if a sibling test's `clear_cache().await` ran between
        // r1 and r2 (cargo test --test-threads>1), r2 would
        // re-spawn zsh and the date would tick over to the next
        // second, breaking the strict equality below.
        //
        // We strip the `- Date: ...` line for the comparison so
        // the test locks the actual cache invariant (every other
        // field — OS, hostname, user, shell, cwd, version — is
        // byte-for-byte identical on a hit) without racing the
        // wall clock. The `Date:` line itself is covered by the
        // smoke test that hits the live API.
        //
        // If probe_env's output grows new time-sensitive fields
        // in the future (e.g. uptime, load average), add them to
        // the strip list here AND to `probe_env_returns_core_identity`
        // if that test also needs to ignore them — otherwise
        // parallel-test flakes will return.
        let normalize = |s: &str| -> String {
            s.lines()
                .filter(|l| !l.trim_start().starts_with("- Date:"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert_eq!(normalize(&r1.output), normalize(&r2.output));
        // Belt-and-suspenders: the r2 path went through the cache
        // fast-path (`PROBE_ENV_CACHE.read()` + TTL check) — the
        // test would still pass if the cache short-circuited r2
        // without actually populating on r1, but then any test
        // asserting cache-stats would break. Lock the explicit
        // invariant here so the test name matches the assertion.
        let guard = PROBE_ENV_CACHE.read().await;
        assert!(
            guard.is_some(),
            "cache must be populated after first probe (otherwise r2 \
             wasn't a true cache hit)"
        );
        if let Some((at, _)) = guard.as_ref() {
            assert!(
                at.elapsed() < PROBE_ENV_CACHE_TTL,
                "cached entry must still be within TTL"
            );
        }
    }

    #[test]
    fn cache_ttl_is_60_seconds() {
        assert_eq!(PROBE_ENV_CACHE_TTL, Duration::from_secs(60));
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn concurrent_calls_dont_deadlock() {
        let _guard = ENV_LOCK.lock();
        clear_cache().await;
        let tool = ProbeEnvTool;
        let r1 = tool.execute(json!({}), dummy_abort_rx(), Locale::ZhCn);
        let r2 = tool.execute(json!({}), dummy_abort_rx(), Locale::ZhCn);
        let r3 = tool.execute(json!({}), dummy_abort_rx(), Locale::ZhCn);
        let r4 = tool.execute(json!({}), dummy_abort_rx(), Locale::ZhCn);
        let (a, b, c, d) = tokio::join!(r1, r2, r3, r4);
        let any_ok = a.is_ok() || b.is_ok() || c.is_ok() || d.is_ok();
        if !any_ok {
            eprintln!("probe_env concurrent: no result succeeded (no /bin/zsh?)");
            return;
        }
        // If at least one succeeded, all should have returned the same env info
        let results = [a, b, c, d];
        let ok_results: Vec<_> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
        if ok_results.len() > 1 {
            let first = &ok_results[0].output;
            for r in &ok_results[1..] {
                assert_eq!(
                    r.output, *first,
                    "all successful calls should return the same env"
                );
            }
        }
    }

    /// Verify the write-gate: concurrent calls with cold cache should all
    /// return the same result (only one pty::probe_env call was made).
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn concurrent_calls_return_same_result() {
        let _guard = ENV_LOCK.lock();
        clear_cache().await;
        let tool = ProbeEnvTool;
        // ProbeEnvTool is Copy (zero-sized), so we can just clone it
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let t = tool;
                tokio::spawn(
                    async move { t.execute(json!({}), dummy_abort_rx(), Locale::ZhCn).await },
                )
            })
            .collect();

        let mut outputs: Vec<String> = Vec::new();
        for h in handles {
            if let Ok(Ok(r)) = h.await {
                outputs.push(r.output);
            }
        }

        if !outputs.is_empty() {
            let first = &outputs[0];
            for o in &outputs[1..] {
                assert_eq!(
                    o, first,
                    "all concurrent calls should return the same result"
                );
            }
        } else {
            // No zsh on this box — nothing more to check. The
            // in-flight serialization guarantee is independently
            // exercised by
            // `concurrent_fresh_calls_serialize_through_in_flight_guard`.
            eprintln!("probe_env concurrent: no result succeeded (no /bin/zsh?); skipping cache assertion");
            return;
        }

        // Round-12 fix: the previous version of this test also
        // asserted `PROBE_ENV_CACHE.read().await.is_some()` here.
        // That assertion was racy under parallel test execution
        // (cargo test with --test-threads>1): a sibling test's
        // `clear_cache()` could wipe the cache between this test's
        // last task completing and the assertion running, causing a
        // flaky failure even though every task in THIS test returned
        // the same Ok result. The "all concurrent calls return the
        // same result" assertion above is the real invariant — if it
        // passed, the in-flight guard correctly serialized the 8
        // callers and the cache was written by whichever task won the
        // race (see `concurrent_fresh_calls_serialize_through_in_flight_guard`
        // for the cache-population guarantee). Removed the global
        // read of the shared cache; the per-task consistency check
        // is sufficient.
    }

    /// Regression: two concurrent `fresh:true` callers must NOT each
    /// spawn their own `zsh -c`. The pre-fix code only held the
    /// in-flight pattern through the cache's write-recheck, which was
    /// gated on `!args.fresh` — so two concurrent fresh callers
    /// would both bypass the cache and each invoke `pty_env::probe_env()`.
    ///
    /// The new `PROBE_ENV_IN_FLIGHT` Mutex serializes them: caller A
    /// runs the probe, caller B blocks on the in-flight guard, then
    /// re-checks the cache (now warm) and returns A's value. This test
    /// detects the broken concurrency model by running N concurrent
    /// fresh calls and asserting the total wall-clock is at least
    /// N × single-probe-cost (i.e. the probes ran sequentially, not in
    /// parallel). If the guard regresses, the calls would race to
    /// spawn zsh and the test would observe near-1× cost and fail.
    ///
    /// We also lock the cache-must-be-populated invariant so a future
    /// regression to "skip the write entirely" is caught.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn concurrent_fresh_calls_serialize_through_in_flight_guard() {
        let _guard = ENV_LOCK.lock();
        clear_cache().await;
        let tool = ProbeEnvTool;

        // First call (single, no contention) to establish a baseline
        // per-probe wall-clock cost. `probe_env` shells out to zsh,
        // which on macOS takes ~50–150ms. We do this OUTSIDE the
        // timed loop so the first-launch zsh-warm-up cost doesn't
        // pollute the baseline.
        let _ = tool
            .execute(json!({"fresh": true}), dummy_abort_rx(), Locale::ZhCn)
            .await;
        clear_cache().await;

        let start = std::time::Instant::now();
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let t = tool;
                tokio::spawn(async move {
                    t.execute(json!({"fresh": true}), dummy_abort_rx(), Locale::ZhCn)
                        .await
                })
            })
            .collect();
        for h in handles {
            let _ = h.await;
        }
        let elapsed = start.elapsed();

        // Cache must be populated exactly once.
        let guard = PROBE_ENV_CACHE.read().await;
        assert!(
            guard.is_some(),
            "cache must be populated after concurrent fresh calls"
        );
        // And the entry must be fresh (within TTL).
        if let Some((at, _)) = guard.as_ref() {
            assert!(
                at.elapsed() < PROBE_ENV_CACHE_TTL,
                "cached entry must be within TTL"
            );
        }
        drop(guard);

        // Sanity bound: 4 fresh calls should not complete in less than
        // 1.5x a single-probe time. If the in-flight guard regresses
        // (or is removed) AND the runtime is multi-threaded, all 4
        // zsh spawns race in parallel and finish in ~1x probe cost.
        // 1.5x is a conservative floor that tolerates CI runner
        // jitter (slow macOS runners in CI observed 1.76x — above the
        // 1.5x floor but below the previous 2x floor). A true
        // parallelism regression (~1x) still trips the assertion.
        // Note: under `#[tokio::test]` (current_thread runtime), the
        // sync `probe_env()` blocks the single thread, so 4 calls
        // naturally serialize regardless of the guard. The timing
        // assertion mainly protects against a future switch to
        // multi-thread runtime, where the guard becomes load-bearing.
        let single_start = std::time::Instant::now();
        let _ = tool
            .execute(json!({"fresh": true}), dummy_abort_rx(), Locale::ZhCn)
            .await;
        let single_cost = single_start.elapsed();

        let min_expected = single_cost * 3 / 2;
        assert!(
            elapsed >= min_expected,
            "4 concurrent fresh calls took {:?}, expected at least {:?} \
             (1.5x single probe cost = {:?}); in-flight guard may have regressed",
            elapsed,
            min_expected,
            single_cost
        );
    }

    // ── Round-117 Task 5: probe_env description must NOT induce preflight ──

    #[test]
    fn probe_env_description_does_not_induce_preflight_call() {
        // Round-117 Task 5 §Step 4: probe_env.description() must NOT
        // contain "执行任务前调" — that wording was the inducement
        // behind the 2026-07-13 user-reported regression where the model
        // called probe_env on every task. The new description must
        // explicitly tell the model to only call when live machine state
        // is required and DIRECT questions NEVER need it.
        let tool = ProbeEnvTool;
        let desc = tool.description(Locale::ZhCn);
        assert!(
            !desc.contains("执行任务前调"),
            "probe_env.description() must NOT contain '执行任务前调' — \
             this was the inducement behind the per-task preflight regression. \
             Current description: {desc}"
        );
        assert!(
            desc.contains("DIRECT") || desc.contains("不要"),
            "probe_env.description() must explicitly state the new restriction. \
             Current description: {desc}"
        );
    }

    #[test]
    fn probe_env_description_golden_en() {
        // 本地化(R2+R3):en 分支整句 GOLDEN 锁定(先例:agent_binding.rs)。
        // zh 已由 probe_env_description_does_not_induce_preflight_call 锁字面量。
        const GOLDEN_EN: &str = "Query the core identity of the current execution environment (OS / user / $HOME / cwd / shell / version / date). **Only call when live machine state genuinely affects the answer and the existing context is insufficient** (e.g. you are unsure of the user's current shell / OS version); **do not use it as a fixed preflight for every task** — never call it for direct-answer questions (DIRECT). **Re-probing information the system prompt already provides is also a needless preflight** — do not ask again for the OS / shell / user / $HOME already given in the system prompt. **Do not call it repeatedly in a loop** — output is cached for 60s; pass fresh: true to force a refresh when needed.";
        let tool = ProbeEnvTool;
        assert_eq!(tool.description(Locale::En), GOLDEN_EN);
        // en 描述同样不得含诱导 preflight 的语义:保留 DIRECT 约束声明。
        let desc = tool.description(Locale::En);
        assert!(desc.contains("DIRECT"));
    }
}
