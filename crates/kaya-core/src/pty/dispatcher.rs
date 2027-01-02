//! PTY dispatcher loop — pure function.
//!
//! The reader thread owns the `portable-pty` master side and pushes raw
//! byte chunks into a `std::sync::mpsc::Sender<Vec<u8>>`; this
//! dispatcher pops from the receiver and calls an `on_emit(chunk,
//! kind)` callback once per chunk. On EOF (channel disconnect) it
//! invokes `on_emit(b"", "eof")` and flips the shared `alive` flag to
//! false so frontends (xterm + LLM observer) can reject further
//! `write_to_shell` / `resize_shell` calls.
//!
//! # Tauri-free
//!
//! This function takes **only** a channel + `Arc<AtomicBool>` + a
//! callback — no `tauri::State`, no `tauri::AppHandle`. The Tauri-side
//! `create_shell_session` command in `src-tauri/src/pty_tauri.rs`
//! closes over `app.emit("shell:output", …)` as the `on_emit` callback
//! and the future kaya-cli TUI pane can close over a
//! `StdoutSink::write` for the same shape. Same code path, two
//! transport adapters.
//!
//! Originally lived in `src-tauri/src/pty.rs`; moved here in Task 4 of
//! the kaya-cli refactor so the CLI can consume the same dispatcher
//! without depending on Tauri.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::Duration;

/// Single raw-bytes stdout chunk. `Vec<u8>` (not `String`) because the
/// xterm frontend renders ANSI escapes as-is and we never decode.
pub type Chunk = Vec<u8>;

/// Dispatcher poll interval — also the latency floor between a chunk
/// landing in `chunks_rx` and `on_emit` firing.
///
/// round-114 (P1-10): bumped from 10ms to 50ms. With the original
/// 10ms, an idle PTY (e.g. user at the prompt, not typing) caused the
/// dispatcher thread to wake 100 times/sec just to check the channel
/// (recv_timeout returns Empty after the timeout). Across N tabs the
/// CPU stays half-awake even when there's no output to emit, which
/// `powermetrics` shows as a measurable idle-CPU bump on laptops
/// (the package can't reach deeper C-states).
///
/// 50ms is still below human perception for individual keystroke
/// echo (typical reaction time 100-150ms), so the UX cost is
/// negligible. The constant is **aliased to** the LLM event
/// emitter's batch cadence (`crate::llm::events::BATCH_INTERVAL_MS`)
/// so any future bump in one place carries through to the other —
/// the dispatcher's "aligns with the upstream batching" rationale
/// only holds if both knobs move together. Round-114 P1-10 lock-in.
const DISPATCHER_POLL_MS: u64 = crate::llm::events::BATCH_INTERVAL_MS;

/// round-139: coalescing cap. When the chunks channel has a backlog
/// (streaming TUI redraws, `cat huge.log`), the dispatcher drains all
/// immediately-available chunks and merges them into ONE `on_emit`
/// call instead of emitting per chunk. This cuts the number of Tauri
/// events (each one is a JSON number-array eval on the MAIN thread)
/// and the number of downstream `append_scrollback` IPC calls by the
/// backlog factor — pre-fix, a burst of N chunks occupied the main
/// thread with N evals + N file-append syscalls, starving the sync
/// `write_to_shell` keystroke command and delaying echo by tens to
/// hundreds of ms (visible as cursor jumping / scrambled input in
/// full-repaint TUIs like Reasonix).
///
/// The cap bounds the merged payload (Tauri serializes Vec<u8> as a
/// JSON number array — ~3.5x blowup) and any remainder is emitted on
/// the next loop iteration, which returns immediately since the
/// channel is non-empty.
const COALESCE_MAX_BYTES: usize = 256 * 1024;

/// round-141: quiet-window frame coalescing. round-139 only merged
/// chunks ALREADY queued at drain time (`try_recv`, never blocks) —
/// real-machine cursor-paint probes (2026-08-03, app_log tag
/// `cursor-paint`) showed that was NOT enough: a full-repaint TUI
/// frame (Reasonix writes its spinner frame as several back-to-back
/// `write(2)` syscalls) still arrived at the WebView as multiple
/// Tauri events, and under main-thread pressure each event painted
/// separately — the mid-frame cursor position (e.g. col 0 right
/// after `\r` / `ESC[nA`) became visible for tens of ms → the
/// user-visible "光标左右乱跳". (Reasonix sends NO sync-output
/// wrapper — 9.3MB of PTY log has zero `?2026h/l` and zero DECRQM
/// queries — and never hides the cursor, so kaya cannot rely on the
/// application to make frames atomic.)
///
/// Fix at the source: after the first chunk of a burst, keep waiting
/// up to `FRAME_QUIET_MS` for a FOLLOW-UP chunk; each arrival resets
/// the quiet window. Multi-syscall frames arrive at the PTY reader
/// within µs–ms of each other, so an 8ms quiet window merges a whole
/// frame into ONE emit → one Tauri event → one `term.write` → xterm
/// parses the full frame atomically and only the end-of-frame cursor
/// position is ever painted. `FRAME_COALESCE_MAX_WAIT_MS` bounds the
/// total wait so a drip-feed (one chunk every <8ms forever) can't
/// delay output indefinitely.
///
/// Latency cost: a lone chunk (e.g. single keystroke echo) is held
/// for one quiet window (8ms) before emit — below one 60Hz frame and
/// imperceptible next to the existing 50ms idle poll cadence.
const FRAME_QUIET_MS: u64 = 8;
/// See `FRAME_QUIET_MS` — total budget across quiet-window resets.
const FRAME_COALESCE_MAX_WAIT_MS: u64 = 24;

/// Task 6 (2026-11-12):一帧 data 输出的 parser credit 元数据。
/// `seq` 由共享台账分配(每会话单调递增,重连/reset 不复用);
/// `raw_bytes` 是该帧的原始解码字节数(合帧后的帧字节数 —— 合帧
/// 是帧形成的一部分),也是前端 ACK 的货币。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameCredit {
    pub seq: u64,
    pub raw_bytes: u64,
}

/// Task 6:dispatcher 的信用闸门。
#[derive(Clone)]
pub enum CreditGate {
    /// 无背压(kaya-cli / 既有测试形态):不预留、无 credit 元数据。
    Unlimited,
    /// Tauri 形态:emit 前经台账原子预留,超预算阻塞 dispatcher
    /// 工作线程直到前端 ACK/reset/close 归还。
    Ledger(Arc<crate::pty::parser_credit::ParserCreditLedger>, String),
    /// 托管 PTY 可挂起形态:按代次预留信用,临时溢出挂起推进代次时旧线程静默退出且不发伪 `"eof"`。
    SuspendableLedger {
        ledger: Arc<crate::pty::parser_credit::ParserCreditLedger>,
        session_id: String,
        generation: u64,
    },
}

/// Task 6:`run_dispatcher_gated` 的结束原因(测试与诊断用)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchEnd {
    /// 正常 EOF:eof 帧已发,会话台账已清。
    Eof,
    /// emit 失败:该帧预留已取消、会话闸已关、等待者已唤醒。
    EmitFailed,
    /// 预留时会话台账已关闭(close/EOF/emit-fail 已发生):
    /// 静默停止,不补发 eof(会话拆除已有归因)。
    Closed,
}

/// 带 parser credit 背压的 dispatcher(Task 6, 2026-11-12)。
///
/// 与 `run_dispatcher` 同一套合帧/quiet-window 语义,额外保证:
/// - 每个 stdout data frame 在 `on_emit` **之前**经 [`CreditGate`]
///   原子预留信用;预留阻塞在 dispatcher 工作线程上(绝不阻塞
///   Tauri UI 线程),reader 的 bounded channel 随之自然填满。
/// - `on_emit` 返回 `Err(())` = emit 失败:取消该帧预留、关会话闸、
///   唤醒等待者,循环立即结束(不 spin / 不重试)。
/// - EOF/control 不占数据信用;EOF 时清会话台账并唤醒。
pub fn run_dispatcher_gated<F>(
    chunks_rx: Receiver<Chunk>,
    alive: Arc<AtomicBool>,
    gate: CreditGate,
    mut on_emit: F,
) -> DispatchEnd
where
    F: FnMut(&[u8], &str, Option<FrameCredit>) -> Result<(), ()>,
{
    loop {
        match chunks_rx.recv_timeout(Duration::from_millis(DISPATCHER_POLL_MS)) {
            Ok(mut chunk) => {
                // round-139 + round-141: merge the burst into ONE emit
                // via the quiet window (see FRAME_QUIET_MS): wait for
                // follow-up chunks of the same frame; each arrival resets
                // the window; already-queued chunks return immediately so
                // backlog drain is free. Disconnected
                // mid-drain just ends the burst — the outer loop's
                // next recv_timeout sees Disconnected again and runs
                // the EOF path.
                let frame_start = std::time::Instant::now();
                while chunk.len() < COALESCE_MAX_BYTES {
                    let elapsed = frame_start.elapsed();
                    let budget = Duration::from_millis(FRAME_COALESCE_MAX_WAIT_MS);
                    if elapsed >= budget {
                        break;
                    }
                    let quiet = Duration::from_millis(FRAME_QUIET_MS).min(budget - elapsed);
                    match chunks_rx.recv_timeout(quiet) {
                        Ok(next) => chunk.extend_from_slice(&next),
                        Err(_) => break, // quiet window elapsed, or EOF
                    }
                }
                // Task 6: emit 前原子预留 parser credit。EOF/control 无
                // 数据信用,不走这里。会话闸已关(close/EOF/fail)时
                // 停止为该会话输出,不补发 eof。
                let credit = match &gate {
                    CreditGate::Unlimited => None,
                    CreditGate::Ledger(ledger, session_id) => {
                        match ledger.reserve(session_id, chunk.len() as u64) {
                            crate::pty::parser_credit::ReserveOutcome::Reserved(seq) => {
                                Some(FrameCredit {
                                    seq,
                                    raw_bytes: chunk.len() as u64,
                                })
                            }
                            crate::pty::parser_credit::ReserveOutcome::Closed => {
                                alive.store(false, Ordering::SeqCst);
                                return DispatchEnd::Closed;
                            }
                        }
                    }
                    CreditGate::SuspendableLedger {
                        ledger,
                        session_id,
                        generation,
                    } => {
                        match ledger.reserve_for_generation(
                            session_id,
                            *generation,
                            chunk.len() as u64,
                        ) {
                            crate::pty::parser_credit::ReserveOutcome::Reserved(seq) => {
                                Some(FrameCredit {
                                    seq,
                                    raw_bytes: chunk.len() as u64,
                                })
                            }
                            crate::pty::parser_credit::ReserveOutcome::Closed => {
                                return DispatchEnd::Closed;
                            }
                        }
                    }
                };
                if on_emit(&chunk, "stdout", credit).is_err() {
                    // emit 失败:取消预留 + 关会话闸 + 唤醒等待者;仅
                    // 零内容诊断(由调用方记录),不重试。
                    match &gate {
                        CreditGate::Unlimited => {}
                        CreditGate::Ledger(ledger, session_id) => {
                            ledger.close_session(session_id);
                        }
                        CreditGate::SuspendableLedger {
                            ledger,
                            session_id,
                            generation,
                        } => {
                            if !ledger.close_session_if_generation(session_id, *generation) {
                                return DispatchEnd::Closed;
                            }
                        }
                    }
                    alive.store(false, Ordering::SeqCst);
                    return DispatchEnd::EmitFailed;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // EOF:先清会话台账(归还全部未消费信用、唤醒等待者),
                // 再发 eof。eof 帧无数据信用;其 emit 失败无需处理。
                match &gate {
                    CreditGate::Unlimited => {}
                    CreditGate::Ledger(ledger, session_id) => {
                        ledger.close_session(session_id);
                    }
                    CreditGate::SuspendableLedger {
                        ledger,
                        session_id,
                        generation,
                    } => {
                        if !ledger.close_session_if_generation(session_id, *generation) {
                            return DispatchEnd::Closed;
                        }
                    }
                }
                let _ = on_emit(b"", "eof", None);
                alive.store(false, Ordering::SeqCst);
                return DispatchEnd::Eof;
            }
        }
    }
}

/// Run the dispatcher main loop until the chunks channel closes.
///
/// `on_emit(chunk, kind)`:
///   - `"stdout"`: a normal chunk landed (raw bytes, ANSI escapes
///     preserved — xterm renders them)
///   - `"eof"`: the reader thread has dropped its sender, meaning the
///     PTY master side has been closed (drop, EOF, or process exit).
///     The dispatcher then flips `alive` to false and returns; any
///     subsequent `write_to_shell` / `resize_shell` should reject.
///
/// The dispatcher returns once EOF has been emitted. The spawning
/// thread (Tauri `create_shell_session`) is responsible for not
/// holding any other references to the master / writer that the
/// caller needs to retain.
///
/// 无背压形态:`CreditGate::Unlimited` 的薄封装 —— on_emit 永不
/// 失败、无 credit 元数据,kaya-cli 与既有测试的消费者签名不变。
pub fn run_dispatcher<F>(chunks_rx: Receiver<Chunk>, alive: Arc<AtomicBool>, mut on_emit: F)
where
    F: FnMut(&[u8], &str),
{
    let _ = run_dispatcher_gated(
        chunks_rx,
        alive,
        CreditGate::Unlimited,
        |chunk, kind, _credit| {
            on_emit(chunk, kind);
            Ok(())
        },
    );
}

// ─── Tests ────────────────────────────────────────────────────────────────
//
// Pure-function tests — no Tauri, no portable-pty. The dispatcher is
// driven by hand-rolled `mpsc::Sender<Chunk>` + a `Vec<(String, String)>`
// log of (data, kind) tuples. Originally in `src-tauri/src/pty.rs::tests`
// alongside the rest of pty.rs's 20-test suite; moved here with the
// function it covers in Task 4 of the kaya-cli refactor.

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;
    use std::thread;

    /// 收集 emit 的 chunks(string + kind),方便断言。
    type EmitLog = Arc<Mutex<Vec<(String, String)>>>;

    fn make_emit_log() -> (EmitLog, impl FnMut(&[u8], &str)) {
        let log: EmitLog = Arc::new(Mutex::new(Vec::new()));
        let log2 = log.clone();
        let emit = move |chunk: &[u8], kind: &str| {
            log2.lock()
                .push((String::from_utf8_lossy(chunk).to_string(), kind.to_string()));
        };
        (log, emit)
    }

    /// 把 chunk 一次 push 到 chunks_tx,**等它真的被 emit**(轮询 log)再返回 ——
    /// 不再用固定 sleep:CI 负载下 dispatcher 线程可能 >30ms 没被调度,两次
    /// send 会落进同一个 quiet window 被合并成一个 emit,断言 `d == "hello"`
    /// 假失败(时序反模式 #1:绝对墙钟阈值)。
    fn pump(chunks_tx: &mpsc::Sender<Chunk>, data: &[u8], log: &EmitLog) {
        let before = log.lock().len();
        chunks_tx.send(data.to_vec()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while log.lock().len() == before {
            assert!(
                std::time::Instant::now() < deadline,
                "dispatcher did not emit within 5s"
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn dispatcher_emits_each_chunk_to_frontend() {
        let (chunks_tx, chunks_rx) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let (log, emit) = make_emit_log();
        let h = thread::spawn(move || run_dispatcher(chunks_rx, alive, emit));

        pump(&chunks_tx, b"hello", &log);
        pump(&chunks_tx, b" world", &log);
        drop(chunks_tx);
        h.join().unwrap();

        let log = log.lock();
        assert!(log.iter().any(|(d, k)| d == "hello" && k == "stdout"));
        assert!(log.iter().any(|(d, k)| d == " world" && k == "stdout"));
        assert!(log.iter().any(|(_, k)| k == "eof"));
    }

    #[test]
    fn dispatcher_emits_eof_when_chunks_channel_closes() {
        let (chunks_tx, chunks_rx) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let (log, emit) = make_emit_log();
        let h = thread::spawn(move || run_dispatcher(chunks_rx, alive, emit));

        drop(chunks_tx);
        h.join().unwrap();

        let log = log.lock();
        assert!(log.iter().any(|(_, k)| k == "eof"));
    }

    #[test]
    fn dispatcher_flips_alive_false_on_eof() {
        let (chunks_tx, chunks_rx) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let alive_for_thread = alive.clone();
        let (_log, emit) = make_emit_log();
        let h = thread::spawn(move || run_dispatcher(chunks_rx, alive_for_thread, emit));

        // 关闭 chunks 触发 EOF
        drop(chunks_tx);
        h.join().unwrap();

        assert!(
            !alive.load(Ordering::SeqCst),
            "alive must flip to false on dispatcher EOF"
        );
    }

    /// round-139: chunks already queued in the channel are merged into
    /// ONE emit (coalescing). Both chunks are sent BEFORE the
    /// dispatcher thread starts, so both are guaranteed to be in the
    /// channel when the loop first drains — no timing assumptions.
    #[test]
    fn dispatcher_coalesces_queued_chunks_into_one_emit() {
        let (chunks_tx, chunks_rx) = mpsc::channel();
        chunks_tx.send(b"hello".to_vec()).unwrap();
        chunks_tx.send(b" world".to_vec()).unwrap();
        let alive = Arc::new(AtomicBool::new(true));
        let (log, emit) = make_emit_log();
        let h = thread::spawn(move || run_dispatcher(chunks_rx, alive, emit));

        drop(chunks_tx);
        h.join().unwrap();

        let log = log.lock();
        assert_eq!(
            log.iter().filter(|(_, k)| k == "stdout").count(),
            1,
            "queued chunks must merge into a single stdout emit: {log:?}"
        );
        assert_eq!(log[0].0, "hello world");
    }

    /// round-141: a frame drip-fed as multiple writes with inter-write
    /// gaps BELOW FRAME_QUIET_MS (how a Go/Rust TUI actually emits a
    /// multi-syscall redraw) merges into ONE emit — the mid-frame
    /// cursor state is never handed to the frontend. With the
    /// round-139 instant-drain-only behavior, chunk 1 would emit
    /// alone because chunks 2/3 haven't landed yet.
    #[test]
    fn dispatcher_quiet_window_merges_drip_fed_frame() {
        let (chunks_tx, chunks_rx) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let (log, emit) = make_emit_log();
        let h = thread::spawn(move || run_dispatcher(chunks_rx, alive, emit));

        // Drip below the 8ms quiet window; well under the 24ms total
        // budget. Sender runs on its own thread so the dispatcher is
        // already blocked in recv when chunk 1 lands.
        let tx = chunks_tx.clone();
        let feeder = thread::spawn(move || {
            for part in [&b"\x1b[6A"[..], &b"status"[..], &b"\r> "[..]] {
                tx.send(part.to_vec()).unwrap();
                thread::sleep(Duration::from_millis(2));
            }
        });
        feeder.join().unwrap();
        // Allow the quiet window + scheduling slack to elapse, then
        // close the channel so the dispatcher exits.
        thread::sleep(Duration::from_millis(120));
        drop(chunks_tx);
        h.join().unwrap();

        let log = log.lock();
        let stdouts: Vec<&str> = log
            .iter()
            .filter(|(_, k)| k == "stdout")
            .map(|(d, _)| d.as_str())
            .collect();
        // 强契约:字节序与完整性 —— 任何合帧/拆分策略都必须满足。
        assert_eq!(stdouts.concat(), "\x1b[6Astatus\r> ");
        // 合帧锁(review round-1 放宽 count==1 → count<=2):2ms drip
        // sleep 在高负载 CI runner 上可能实际醒在 8ms quiet window 之后
        // (macOS 共享 runner 调度延迟 >8ms 不罕见),此时 part1 单独
        // emit 是正确行为而非 bug。无 quiet-window 合帧时 3 个 part
        // 一定是 3 次 emit,count<=2 仍锁住合并行为本身。
        assert!(
            stdouts.len() <= 2,
            "drip-fed frame parts must coalesce (got {} emits): {stdouts:?}",
            stdouts.len()
        );
    }

    /// round-141: bursts separated by MORE than the coalescing budget
    /// stay separate emits — the quiet window must not glue unrelated
    /// output together (echo of two slow keystrokes, spinner ticks).
    #[test]
    fn dispatcher_quiet_window_splits_bursts_beyond_max_wait() {
        let (chunks_tx, chunks_rx) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let (log, emit) = make_emit_log();
        let h = thread::spawn(move || run_dispatcher(chunks_rx, alive, emit));

        chunks_tx.send(b"tick-1".to_vec()).unwrap();
        // 80ms ≫ FRAME_COALESCE_MAX_WAIT_MS (24ms): the first burst
        // must have emitted long before the second arrives.
        thread::sleep(Duration::from_millis(80));
        chunks_tx.send(b"tick-2".to_vec()).unwrap();
        thread::sleep(Duration::from_millis(120));
        drop(chunks_tx);
        h.join().unwrap();

        let log = log.lock();
        let stdouts: Vec<&str> = log
            .iter()
            .filter(|(_, k)| k == "stdout")
            .map(|(d, _)| d.as_str())
            .collect();
        assert_eq!(stdouts, ["tick-1", "tick-2"]);
    }

    // ─── Task 6 (2026-11-12): parser credit 背压 ─────────────────────

    use crate::pty::parser_credit::{AckRange, ParserCreditLedger};

    /// 与生产拓扑同构的小预算台账:per session 64B/4 帧,global 256B/16 帧。
    fn gated_ledger() -> Arc<ParserCreditLedger> {
        let l = ParserCreditLedger::new(crate::pty::parser_credit::CreditBudgets {
            per_session_bytes: 64,
            per_session_frames: 4,
            global_bytes: 256,
            global_frames: 16,
        });
        l.register_session("s1");
        l.reset("s1", "consumer-1");
        Arc::new(l)
    }

    type GatedLog = Arc<Mutex<Vec<(String, String, Option<(u64, u64)>)>>>;

    /// 每次 emit 都在 `mpsc` 通道上发一个 token:测试用 `recv_timeout`
    /// 做**条件等待**(emit 真的发生了/没发生),不再 sleep + 轮询墙钟。
    #[allow(clippy::type_complexity)]
    fn make_gated_emit_log() -> (
        GatedLog,
        mpsc::Receiver<()>,
        impl FnMut(&[u8], &str, Option<super::FrameCredit>) -> Result<(), ()>,
    ) {
        let log: GatedLog = Arc::new(Mutex::new(Vec::new()));
        let log2 = log.clone();
        let (emit_tx, emit_rx) = mpsc::channel();
        let emit = move |chunk: &[u8], kind: &str, credit: Option<super::FrameCredit>| {
            log2.lock().push((
                String::from_utf8_lossy(chunk).to_string(),
                kind.to_string(),
                credit.map(|c| (c.seq, c.raw_bytes)),
            ));
            let _ = emit_tx.send(());
            Ok(())
        };
        (log, emit_rx, emit)
    }

    /// 等到「stdout 帧数 ≥ target」。token 只用来唤醒等待;目标是否
    /// 达成按 log 计数判断,因此 eof token 不会被当成数据帧。
    fn wait_for_stdout_emits(emit_rx: &mpsc::Receiver<()>, log: &GatedLog, target: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let emitted = |log: &GatedLog| log.lock().iter().filter(|(_, k, _)| k == "stdout").count();
        while emitted(log) < target {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "dispatcher did not emit {target} stdout frame(s) within 5s (got {})",
                emitted(log)
            );
            match emit_rx.recv_timeout(remaining) {
                Ok(()) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    assert!(
                        emitted(log) >= target,
                        "emit channel closed before {target} stdout frame(s) (got {})",
                        emitted(log)
                    );
                    return;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }

    /// RED 覆盖 1(预算侧):预留先于 emit,帧携带单调 seq + 原始字节数。
    #[test]
    fn gated_reserve_precedes_emit_with_monotonic_seq_and_raw_bytes() {
        let ledger = gated_ledger();
        let (chunks_tx, chunks_rx) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let (log, emit_rx, emit) = make_gated_emit_log();
        let h = thread::spawn(move || {
            super::run_dispatcher_gated(
                chunks_rx,
                alive,
                super::CreditGate::Ledger(ledger, "s1".into()),
                emit,
            )
        });

        chunks_tx.send(b"ab".to_vec()).unwrap();
        chunks_tx.send(b"cde".to_vec()).unwrap();
        wait_for_stdout_emits(&emit_rx, &log, 1);
        drop(chunks_tx);
        h.join().unwrap();

        let log = log.lock();
        let stdouts: Vec<&(String, String, Option<(u64, u64)>)> =
            log.iter().filter(|(_, k, _)| k == "stdout").collect();
        // 两个 burst 分开(>24ms? 这里连续发送,可能被 quiet window 合并 —
        // 允许 1 或 2 个 emit,但 seq/字节元数据必须精确)。
        assert!(!stdouts.is_empty());
        let mut seqs: Vec<u64> = stdouts
            .iter()
            .filter_map(|(_, _, c)| c.map(|(s, _)| s))
            .collect();
        seqs.sort();
        assert_eq!(
            seqs,
            (1..=stdouts.len() as u64).collect::<Vec<_>>(),
            "seq 必须从 1 单调递增"
        );
        let total_bytes: u64 = stdouts
            .iter()
            .filter_map(|(_, _, c)| c.map(|(_, b)| b))
            .sum();
        assert_eq!(total_bytes, 5, "raw_bytes 必须等于帧原始字节数");
        // EOF 无数据信用。
        assert!(log.iter().any(|(_, k, c)| k == "eof" && c.is_none()));
    }

    /// RED 覆盖 3(全局饱和):信用耗尽时 dispatcher 停住,ACK 后按 FIFO
    /// 无损恢复,无跨会话丢弃。
    ///
    /// 「停在预算上限」用台账的测试缝(**reserve 进入等待的计数**)观察,
    /// 不用 sleep + 断言没进展:高负载 CI 上 100ms 内 dispatcher 可能
    /// 还没被调度,那种断言既可能假失败也可能假通过。
    #[test]
    fn gated_stalls_at_budget_then_resumes_fifo_without_loss() {
        let ledger = gated_ledger();
        let (chunks_tx, chunks_rx) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let (log, emit_rx, emit) = make_gated_emit_log();
        let ledger_for_thread = ledger.clone();
        let h = thread::spawn(move || {
            super::run_dispatcher_gated(
                chunks_rx,
                alive,
                super::CreditGate::Ledger(ledger_for_thread, "s1".into()),
                emit,
            )
        });

        // 每帧 6B("frame0")。per-session 帧预算 = 4:前 4 帧各占 1 个
        // outstanding 帧;第 5 帧 outstanding=5 > 4 → 阻塞(字节 30B 仍
        // 低于 64B 字节上限,恰好隔离「帧数」这一维)。
        // 逐帧等 emit 信号(避免 quiet window 合并)。
        for i in 0..4 {
            chunks_tx
                .send(format!("frame{i}").as_bytes().to_vec())
                .unwrap();
            wait_for_stdout_emits(&emit_rx, &log, i + 1);
        }
        // 第 5 帧必须停在 per-session 帧预算上。等待「reserve 进入
        // condvar」这一事实,而不是等墙钟。
        let waits = ledger.reserve_wait_count();
        chunks_tx.send(b"frame4".to_vec()).unwrap();
        assert!(
            ledger.wait_for_reserve_waits(waits + 1, Duration::from_secs(5)),
            "dispatcher must stall at per-session frame budget"
        );
        assert_eq!(
            log.lock().iter().filter(|(_, k, _)| k == "stdout").count(),
            4,
            "stalled frame must not be emitted before credit returns"
        );

        // ACK 全部 outstanding(seq 1..=4,每帧 6B)→ 唤醒 → 继续 FIFO。
        let acked = ledger
            .ack(
                "s1",
                "consumer-1",
                &[AckRange {
                    start_seq: 1,
                    end_seq: 4,
                    raw_bytes: 24,
                }],
            )
            .expect("ack must succeed");
        assert_eq!(acked.released_frames, 4);

        wait_for_stdout_emits(&emit_rx, &log, 5);
        drop(chunks_tx);
        h.join().unwrap();

        // 字节完整性:全部 emit 的 stdout 数据按序拼接 == 发送的 5 帧拼接。
        let log = log.lock();
        let concat: String = log
            .iter()
            .filter(|(_, k, _)| k == "stdout")
            .map(|(d, _, _)| d.as_str())
            .collect();
        assert_eq!(
            concat,
            (0..5).map(|i| format!("frame{i}")).collect::<String>(),
            "no loss/reorder across stall-resume"
        );
    }

    /// RED 覆盖(emit 失败):on_emit 返回 Err → 取消预留、关闸、唤醒,
    /// dispatcher 立即结束,不 spin/retry。
    #[test]
    fn gated_emit_failure_cancels_reservation_closes_gate_and_stops() {
        let ledger = gated_ledger();
        let (chunks_tx, chunks_rx) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let alive_check = alive.clone();
        let ledger2 = ledger.clone();
        // 第一个 emit 占住预算并返回 Err。
        let emit_fail =
            move |_chunk: &[u8], _kind: &str, _credit: Option<super::FrameCredit>| Err(());
        let h = thread::spawn(move || {
            super::run_dispatcher_gated(
                chunks_rx,
                alive,
                super::CreditGate::Ledger(ledger2, "s1".into()),
                emit_fail,
            )
        });
        chunks_tx.send(b"first".to_vec()).unwrap();
        let end = h.join().unwrap();
        assert_eq!(end, super::DispatchEnd::EmitFailed);
        assert!(
            !alive_check.load(Ordering::SeqCst),
            "alive must flip false on emit failure"
        );
        // 预留已取消 + 会话闸关闭:台账清账。
        let snap = ledger.snapshot();
        assert_eq!(snap.global_bytes, 0);
        assert!(!snap.sessions.contains_key("s1"));
    }

    /// RED 覆盖(EOF 清账):EOF 帧无数据信用,且 EOF 清掉会话台账。
    #[test]
    fn gated_eof_carries_no_credit_and_clears_ledger() {
        let ledger = gated_ledger();
        let (chunks_tx, chunks_rx) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let (log, emit_rx, emit) = make_gated_emit_log();
        let ledger2 = ledger.clone();
        let h = thread::spawn(move || {
            super::run_dispatcher_gated(
                chunks_rx,
                alive,
                super::CreditGate::Ledger(ledger2, "s1".into()),
                emit,
            )
        });
        chunks_tx.send(b"data".to_vec()).unwrap();
        wait_for_stdout_emits(&emit_rx, &log, 1);
        drop(chunks_tx);
        let end = h.join().unwrap();
        assert_eq!(end, super::DispatchEnd::Eof);
        let snap = ledger.snapshot();
        assert!(
            !snap.sessions.contains_key("s1"),
            "EOF must clear the session ledger"
        );
        assert_eq!(snap.global_bytes, 0);
        let log = log.lock();
        assert!(log.iter().any(|(_, k, c)| k == "eof" && c.is_none()));
    }
}
