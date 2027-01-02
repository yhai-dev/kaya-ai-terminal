//! Task 6 (2026-11-12, PTY 输出端到端背压):前端 parser credit 台账。
//!
//! 背景:Tauri 事件 `shell:output` 是 fire-and-forget —— Rust emit 之后
//! 帧可能在前端 pendingOutput 合帧窗 / scrollbackBuffer / orphan buffer
//! 里无限积压(隐藏 pane 停止解析、WebView 重载、router 未就绪等),PTY
//! 侧旧有的 64×64KiB channel 只挡住 dispatcher 上游,挡不住
//! 「emit 成功但前端永远不再消费」的泄漏。本台账把每一帧 data 输出在
//! emit 前原子计入「未消费信用」,前端 parser 完成(onParsed)后经窄
//! IPC `shell_output_ack` 按精确范围归还;consumer 重载经
//! `shell_output_reset` 整会话清账换 consumer。信用耗尽时 dispatcher
//! 线程(不是 Tauri UI 线程)在 condvar 上等待,reader 的 bounded
//! channel 自然填满,PTY 子进程在 write(2) 暂停 —— 端到端背压。
//!
//! 不变量(brief 批准协议):
//! - 每会话单调递增 u64 seq,重连/reset 不复用;reconnect 是新
//!   session_id + 新台账条目。
//! - 预算:每会话 512 KiB 且 1024 帧,全局 16 MiB 且 16384 帧;合帧上限
//!   256 KiB 保证单帧总能进单会话字节窗。
//! - ACK 整条原子:任一 range 未通过校验,整单释放为零(duplicate /
//!   consumer 不匹配/stale 返回 Ok-零释放;结构性 malformed 返回 Err,
//!   同样零释放)。绝不 clamp 伪造水位,绝不用超时补信用。
//! - 整单预算:range 条数与总帧数同以每会话帧预算为上限(生产 1024),
//!   防止 crafted IPC 用海量 range 放大持锁时间;结构性错误一律固定
//!   短码,不回显调用方传入的数值。
//! - emit 失败 = 取消该预留 + 关会话闸 + 唤醒等待者 + 仅零内容诊断。
//! - close / EOF / reset 都精确归还信用并唤醒;同 consumer 重复 reset
//!   幂等;新 consumer 使旧 consumer 的 ACK 永久失配。

use std::collections::{BTreeMap, HashMap};
use std::sync::{Condvar, Mutex};

/// 信用预算。生产值见 [`CreditBudgets::PRODUCTION`];测试用小预算构造
/// 「慢消费在精确限额处停住」的确定性场景。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreditBudgets {
    pub per_session_bytes: u64,
    pub per_session_frames: u64,
    pub global_bytes: u64,
    pub global_frames: u64,
}

impl CreditBudgets {
    /// 批准协议预算:per session 512 KiB AND 1024 outstanding frames;
    /// global 16 MiB AND 16384 frames。
    pub const PRODUCTION: Self = Self {
        per_session_bytes: 512 * 1024,
        per_session_frames: 1024,
        global_bytes: 16 * 1024 * 1024,
        global_frames: 16384,
    };
}

/// 一条待归还范围(已由 wire 层解析成 u64;wire 上的十进制字符串
/// 校验在 pty_tauri 命令层完成,malformed 到不了这里)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AckRange {
    pub start_seq: u64,
    pub end_seq: u64,
    pub raw_bytes: u64,
}

/// `reserve` 的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReserveOutcome {
    /// 预留成功,携带分配的 seq。
    Reserved(u64),
    /// 会话已关闭/移除 —— dispatcher 必须停止为该会话等待。
    Closed,
}

/// `reset` 的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetOutcome {
    /// 清账完成,携带归还的信用(首次清账非零;同 consumer 重复
    /// reset 且期间无新帧时为零 —— 幂等)。
    Released {
        bytes: u64,
        frames: u64,
        /// 持锁清账时已分配的最大 seq;前端只清理 ≤ 该水位的 lease。
        through_seq: u64,
    },
    /// 会话不存在(已 close/EOF)—— 幂等 no-op。
    UnknownSession,
}

/// `ack` 的结果。`released` 恒为零的单据表示「合法但失配」
/// (duplicate / 已移除 / consumer 不匹配 / stale),不是错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AckReceipt {
    pub released_bytes: u64,
    pub released_frames: u64,
}

impl AckReceipt {
    fn zero() -> Self {
        Self {
            released_bytes: 0,
            released_frames: 0,
        }
    }
}

/// 单会话台账。
struct SessionCredit {
    /// 下一个分配的 seq(1 起;永不复位,永不复用)。
    next_seq: u64,
    /// 当前派发器代次(临时 UI 溢出挂起时递增以失效旧工作线程,同时保留单调 `next_seq` 与 `consumer`)。
    generation: u64,
    /// 当前 consumer;空串 = 尚未有 consumer reset(JS 首帧到达前)。
    consumer: String,
    /// outstanding:seq -> 原始帧字节数。
    outstanding: BTreeMap<u64, u64>,
    /// `outstanding` 全部字节的累计值。reserve 在持锁重试路径上用它
    /// 判断字节预算,避免每次唤醒都重新求和(O(n²));插入 / 归还 /
    /// 清账三处同步维护,并由测试对账(见 `assert_bytes_reconciled`)。
    outstanding_bytes: u64,
}

impl SessionCredit {
    fn outstanding_bytes(&self) -> u64 {
        self.outstanding_bytes
    }

    #[cfg(test)]
    fn recount_outstanding_bytes(&self) -> u64 {
        self.outstanding.values().sum()
    }
}

struct LedgerInner {
    sessions: HashMap<String, SessionCredit>,
    global_bytes: u64,
    global_frames: u64,
    budgets: CreditBudgets,
}

/// 共享台账:一把 Mutex + 一个 Condvar 协调全部会话。等待只发生在
/// dispatcher 工作线程上。
pub struct ParserCreditLedger {
    inner: Mutex<LedgerInner>,
    condvar: Condvar,
    /// 测试缝:记录 reserve 进入 condvar 等待的累计次数。让「真的停在
    /// 预算上限」可以在**无墙钟**的情况下被观察到(sleep + 断言没进展
    /// 在高负载 CI 上是时序反模式)。生产构建整体消失。
    #[cfg(any(test, feature = "test-helpers"))]
    reserve_waits: ReserveWaitObservation,
}

/// 见 [`ParserCreditLedger::reserve_waits`]。
#[cfg(any(test, feature = "test-helpers"))]
struct ReserveWaitObservation {
    count: Mutex<u64>,
    cv: Condvar,
}

/// ACK 结构性拒绝的固定短码(零内容诊断:不含任何调用方传入的
/// seq / 字节数字符串)。结构性拒绝不可对账 —— 前端命中白名单后按精确
/// session 失败关闭(`close_session` 归还信用),而不是静默计数。
const ACK_RANGE_START_ZERO: &str = "ack_range_start_zero";
const ACK_RANGE_REVERSED: &str = "ack_range_reversed";
const ACK_RANGE_SPAN_OVERFLOW: &str = "ack_range_span_overflow";
const ACK_RANGE_SPAN_EXCEEDS_LIMIT: &str = "ack_range_span_exceeds_limit";
const ACK_BATCH_TOO_MANY_RANGES: &str = "ack_batch_too_many_ranges";
const ACK_BATCH_TOO_MANY_FRAMES: &str = "ack_batch_too_many_frames";
const ACK_RANGE_BYTE_SUM_MISMATCH: &str = "ack_range_byte_sum_mismatch";

/// **单 range** 的帧上限(2026-11-16,#187 review):与
/// [`CreditBudgets::PRODUCTION`] 的 `per_session_frames` 同值。ack 的整单
/// 预算另按同一值限制 range 条数与总帧数;两处语义同源,由
/// `single_range_cap_matches_session_frame_budget` 锁定,避免未来只改一处。
const ACK_RANGE_MAX_FRAMES: u64 = 1024;

/// `PtyState::default()`(测试形态)使用生产预算。
impl Default for ParserCreditLedger {
    fn default() -> Self {
        Self::production()
    }
}

/// T6 fix round 1:ACK range 的结构性形状校验(两种 profile 语义一致)。
///
/// - `start_seq == 0` 直接拒(seq 从 1 起);
/// - span 用 checked arithmetic —— 旧实现的 `end - start + 1` 在
///   start=0/end=u64::MAX 时 debug panic、release wrap 为 0 并绕过
///   `ACK_RANGE_MAX_FRAMES` 检查;
/// - 返回 Ok(span)(≤ `ACK_RANGE_MAX_FRAMES` 已保证),供存在性循环做
///   有界遍历。
///
/// 错误一律是固定短码,不回显调用方传入的 seq。
fn validate_ack_range_shape(r: &AckRange) -> Result<u64, &'static str> {
    if r.start_seq == 0 {
        return Err(ACK_RANGE_START_ZERO);
    }
    if r.end_seq < r.start_seq {
        return Err(ACK_RANGE_REVERSED);
    }
    let span = r
        .end_seq
        .checked_sub(r.start_seq)
        .and_then(|d| d.checked_add(1))
        .ok_or(ACK_RANGE_SPAN_OVERFLOW)?;
    if span > ACK_RANGE_MAX_FRAMES {
        return Err(ACK_RANGE_SPAN_EXCEEDS_LIMIT);
    }
    Ok(span)
}

/// 整单 ACK 的 work 上界(2026-11-15,内存治理终审)。
///
/// 单 range ≤1024 帧之外,整单的 range 条数与总帧数也必须设限:合法
/// ACK 至多归还本会话全部 outstanding 帧(≤ `per_session_frames`),
/// 因此两者同以该预算为上限。没有这条闸,本机 crafted IPC 可以用海量
/// range 放大持锁时间(每条 range 都要在全局 Mutex 内做存在性遍历)。
///
/// 校验顺序固定:条数 → 每 range 形状 → 总帧数。任一不过整单零释放;
/// 预算是既有台账预算,不新增可配置项。
fn validate_ack_batch_shape(
    ranges: &[AckRange],
    per_session_frames: u64,
) -> Result<(), &'static str> {
    if ranges.len() as u64 > per_session_frames {
        return Err(ACK_BATCH_TOO_MANY_RANGES);
    }
    let mut total: u64 = 0;
    for r in ranges {
        total = total.saturating_add(validate_ack_range_shape(r)?);
    }
    if total > per_session_frames {
        return Err(ACK_BATCH_TOO_MANY_FRAMES);
    }
    Ok(())
}

impl ParserCreditLedger {
    pub fn new(budgets: CreditBudgets) -> Self {
        Self {
            inner: Mutex::new(LedgerInner {
                sessions: HashMap::new(),
                global_bytes: 0,
                global_frames: 0,
                budgets,
            }),
            condvar: Condvar::new(),
            #[cfg(any(test, feature = "test-helpers"))]
            reserve_waits: ReserveWaitObservation {
                count: Mutex::new(0),
                cv: Condvar::new(),
            },
        }
    }

    /// 生产预算构造。
    pub fn production() -> Self {
        Self::new(CreditBudgets::PRODUCTION)
    }

    /// 会话建立时登记。重复登记为幂等 no-op(不重置 seq、不清账)。
    pub fn register_session(&self, session_id: &str) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.sessions
            .entry(session_id.to_string())
            .or_insert_with(|| SessionCredit {
                next_seq: 1,
                generation: 1,
                consumer: String::new(),
                outstanding: BTreeMap::new(),
                outstanding_bytes: 0,
            });
    }

    /// 开启新的可挂起派发器代次：清空残留未决信用并推进 `generation`，严格保留单调 `next_seq` 与 `consumer`。
    pub fn begin_dispatcher_generation(&self, session_id: &str) -> u64 {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (released_bytes, released_frames, gen) = {
            let s = g
                .sessions
                .entry(session_id.to_string())
                .or_insert_with(|| SessionCredit {
                    next_seq: 1,
                    generation: 0,
                    consumer: String::new(),
                    outstanding: BTreeMap::new(),
                    outstanding_bytes: 0,
                });
            let rb = s.outstanding_bytes;
            let rf = s.outstanding.len() as u64;
            s.outstanding.clear();
            s.outstanding_bytes = 0;
            s.generation = s.generation.wrapping_add(1).max(1);
            (rb, rf, s.generation)
        };
        g.global_bytes -= released_bytes;
        g.global_frames -= released_frames;
        self.condvar.notify_all();
        gen
    }

    /// 临时挂起指定代次的派发器：归还该会话未决信用并推进 `generation` 使旧派发器线程立即失效退出，保留 `next_seq` 与 `consumer`。
    pub fn suspend_generation(&self, session_id: &str, generation: u64) -> bool {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some((rb, rf)) = g
            .sessions
            .get_mut(session_id)
            .filter(|s| s.generation == generation)
            .map(|s| {
                let (rb, rf) = (s.outstanding_bytes, s.outstanding.len() as u64);
                s.outstanding.clear();
                s.outstanding_bytes = 0;
                s.generation = s.generation.wrapping_add(1).max(1);
                (rb, rf)
            })
        else {
            return false;
        };
        g.global_bytes -= rb;
        g.global_frames -= rf;
        self.condvar.notify_all();
        true
    }

    /// 测试缝:reserve 即将在 condvar 上等待。生产构建为空。
    #[cfg(any(test, feature = "test-helpers"))]
    fn note_reserve_wait(&self) {
        let mut count = self
            .reserve_waits
            .count
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *count = count.wrapping_add(1);
        self.reserve_waits.cv.notify_all();
    }

    /// 测试缝:reserve 进入等待的累计次数。
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn reserve_wait_count(&self) -> u64 {
        *self
            .reserve_waits
            .count
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// 测试缝:等到「至少 `target` 次 reserve 进入等待」,或超时。
    /// 返回 false 表示没等到 —— 测试据此把「阻塞」写成条件等待而不是
    /// sleep + 断言没进展。
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn wait_for_reserve_waits(&self, target: u64, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut count = self
            .reserve_waits
            .count
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        while *count < target {
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            count = self
                .reserve_waits
                .cv
                .wait_timeout(count, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }

    /// emit 前原子预留一帧信用。超预算时在 condvar 上等待(带 close
    /// 检查),被 ack/reset/close/fail 唤醒后重试。返回分配到的 seq。
    pub fn reserve(&self, session_id: &str, raw_bytes: u64) -> ReserveOutcome {
        self.reserve_inner(session_id, None, raw_bytes)
    }

    /// 绑定派发器代次的原子预留：代次已被 `suspend_generation` / 新代次推进时立即返回 `Closed`。
    pub fn reserve_for_generation(
        &self,
        session_id: &str,
        generation: u64,
        raw_bytes: u64,
    ) -> ReserveOutcome {
        self.reserve_inner(session_id, Some(generation), raw_bytes)
    }

    fn reserve_inner(
        &self,
        session_id: &str,
        expected_gen: Option<u64>,
        raw_bytes: u64,
    ) -> ReserveOutcome {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let budgets = g.budgets;
        loop {
            // 先读全局计数(不可变借用结束)再取会话可变借用,避免冲突。
            let (global_bytes, global_frames) = {
                let gref = &*g;
                (gref.global_bytes, gref.global_frames)
            };
            match g.sessions.get_mut(session_id) {
                None => return ReserveOutcome::Closed,
                Some(s) if expected_gen.is_some_and(|eg| s.generation != eg) => {
                    return ReserveOutcome::Closed;
                }
                Some(s) => {
                    let fits_session = s.outstanding_bytes.saturating_add(raw_bytes)
                        <= budgets.per_session_bytes
                        && s.outstanding.len() as u64 + 1 <= budgets.per_session_frames;
                    let fits_global = global_bytes.saturating_add(raw_bytes)
                        <= budgets.global_bytes
                        && global_frames + 1 <= budgets.global_frames;
                    if fits_session && fits_global {
                        let seq = s.next_seq;
                        s.next_seq += 1;
                        s.outstanding.insert(seq, raw_bytes);
                        s.outstanding_bytes = s.outstanding_bytes.saturating_add(raw_bytes);
                        g.global_bytes += raw_bytes;
                        g.global_frames += 1;
                        return ReserveOutcome::Reserved(seq);
                    }
                    #[cfg(any(test, feature = "test-helpers"))]
                    self.note_reserve_wait();
                    g = self.condvar.wait(g).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
    }

    /// 前端按精确范围归还。整条原子:consumer 校验 + 整单预算(条数 /
    /// 总帧数)+ 每个 range 的完整性(全部 seq 在账、字节和精确)全部
    /// 通过才释放;任一不过,整单释放为零。
    ///
    /// 返回 `Err` 仅表示结构性 malformed(整单超出 range 条数 / 总帧数
    /// 预算、end < start、单 range 超 1024 帧、字节和不符)—— 同样零
    /// 释放,固定短码用于可见诊断;duplicate / partially present /
    /// seq 不在账 / consumer 不匹配 / stale 返回 `Ok` 零释放(重连竞争
    /// 的正常形态,不视为错误)。
    pub fn ack(
        &self,
        session_id: &str,
        consumer_id: &str,
        ranges: &[AckRange],
    ) -> Result<AckReceipt, String> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(s) = g.sessions.get(session_id) else {
            // 会话已 close/EOF:ledger 已清,任何 ACK 都匹配不到 ——
            // 零释放幂等 no-op。
            return Ok(AckReceipt::zero());
        };
        if s.consumer != consumer_id || s.consumer.is_empty() {
            // 旧 consumer / 从未 reset:不能匹配,零释放。
            return Ok(AckReceipt::zero());
        }
        // 整单预算先于逐 range 校验:形状与总帧数都有界,持锁遍历因此
        // 有界(≤ per_session_frames 帧 / 条)。
        let per_session_frames = g.budgets.per_session_frames;
        validate_ack_batch_shape(ranges, per_session_frames).map_err(str::to_owned)?;
        // 先全量校验,再统一释放(整单原子)。
        for r in ranges {
            let mut sum: u64 = 0;
            for seq in r.start_seq..=r.end_seq {
                match s.outstanding.get(&seq) {
                    Some(bytes) => sum += *bytes,
                    // duplicate / 已移除 / partially present / stale:
                    // 重连竞争的正常形态 —— 整单零释放,首缺即退。
                    None => return Ok(AckReceipt::zero()),
                }
            }
            if sum != r.raw_bytes {
                return Err(ACK_RANGE_BYTE_SUM_MISMATCH.to_string());
            }
        }
        let mut released_bytes = 0u64;
        let mut released_frames = 0u64;
        let s = g.sessions.get_mut(session_id).expect("checked above");
        for r in ranges {
            for seq in r.start_seq..=r.end_seq {
                if let Some(bytes) = s.outstanding.remove(&seq) {
                    released_bytes += bytes;
                    released_frames += 1;
                }
            }
        }
        s.outstanding_bytes -= released_bytes;
        g.global_bytes -= released_bytes;
        g.global_frames -= released_frames;
        if released_bytes > 0 || released_frames > 0 {
            self.condvar.notify_all();
        }
        Ok(AckReceipt {
            released_bytes,
            released_frames,
        })
    }

    /// consumer 重载/复位:清掉该会话全部 outstanding、把当前 consumer
    /// 设为给定值、精确归还一次信用并唤醒等待者。seq 永不复位。
    /// 同 consumer 重复调用幂等;新 consumer 使旧 consumer 的
    /// ACK 从此失配。会话不存在 = 幂等 no-op(返回 UnknownSession)。
    pub fn reset(&self, session_id: &str, consumer_id: &str) -> ResetOutcome {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(s) = g.sessions.get_mut(session_id) else {
            return ResetOutcome::UnknownSession;
        };
        let released_bytes = s.outstanding_bytes;
        let released_frames = s.outstanding.len() as u64;
        let through_seq = s.next_seq.saturating_sub(1);
        s.outstanding.clear();
        s.outstanding_bytes = 0;
        s.consumer = consumer_id.to_string();
        g.global_bytes -= released_bytes;
        g.global_frames -= released_frames;
        self.condvar.notify_all();
        ResetOutcome::Released {
            bytes: released_bytes,
            frames: released_frames,
            through_seq,
        }
    }

    /// close / EOF / emit 失败共用:移除会话台账,归还其全部信用,
    /// 唤醒全部等待者。幂等 —— 新 session_id 天然不受旧会话影响。
    /// 会话移除即 reserve 的 `Closed` 语义(不需要额外的 closed 标志)。
    pub fn close_session(&self, session_id: &str) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = g.sessions.remove(session_id) {
            g.global_bytes -= s.outstanding_bytes();
            g.global_frames -= s.outstanding.len() as u64;
        }
        self.condvar.notify_all();
    }

    /// 仅当 `session_id` 仍处于 `generation` 代次时才移除会话台账并返回 `true`；
    /// 若代次已被挂起/替换或会话已不存在，绝不触碰新代次状态并返回 `false`。
    pub fn close_session_if_generation(&self, session_id: &str, generation: u64) -> bool {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !g
            .sessions
            .get(session_id)
            .is_some_and(|s| s.generation == generation)
        {
            return false;
        }
        if let Some(s) = g.sessions.remove(session_id) {
            g.global_bytes -= s.outstanding_bytes();
            g.global_frames -= s.outstanding.len() as u64;
        }
        self.condvar.notify_all();
        true
    }

    /// 测试/诊断用快照(仅计数与字节,零内容)。
    pub fn snapshot(&self) -> LedgerSnapshot {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        LedgerSnapshot {
            global_bytes: g.global_bytes,
            global_frames: g.global_frames,
            budgets: g.budgets,
            sessions: g
                .sessions
                .iter()
                .map(|(id, s)| {
                    (
                        id.clone(),
                        SessionSnapshot {
                            next_seq: s.next_seq,
                            outstanding_bytes: s.outstanding_bytes(),
                            outstanding_frames: s.outstanding.len() as u64,
                            consumer_set: !s.consumer.is_empty(),
                        },
                    )
                })
                .collect(),
        }
    }
}

/// 零内容诊断快照。
#[derive(Debug, Clone)]
pub struct LedgerSnapshot {
    pub global_bytes: u64,
    pub global_frames: u64,
    /// 当前生效的预算(生产值锁定见 `PRODUCTION` 与 IPC 侧回归)。
    pub budgets: CreditBudgets,
    pub sessions: HashMap<String, SessionSnapshot>,
}

#[derive(Debug, Clone)]
pub struct SessionSnapshot {
    pub next_seq: u64,
    pub outstanding_bytes: u64,
    pub outstanding_frames: u64,
    pub consumer_set: bool,
}

// ─── Tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    /// 小预算:per session 64 B / 4 frames,global 256 B / 16 frames。
    /// 单帧必须 ≤ 64 B 才能进单会话窗。
    fn small_budgets() -> CreditBudgets {
        CreditBudgets {
            per_session_bytes: 64,
            per_session_frames: 4,
            global_bytes: 256,
            global_frames: 16,
        }
    }

    fn ledger() -> ParserCreditLedger {
        ParserCreditLedger::new(small_budgets())
    }

    fn reserve(ledger: &ParserCreditLedger, session: &str, bytes: u64) -> u64 {
        match ledger.reserve(session, bytes) {
            ReserveOutcome::Reserved(seq) => seq,
            ReserveOutcome::Closed => panic!("reserve returned Closed for {session}"),
        }
    }

    /// 默认 consumer 形态:登记 → reset 设定 consumer → 预留。
    fn setup_session(ledger: &ParserCreditLedger, session: &str, consumer: &str) {
        ledger.register_session(session);
        ledger.reset(session, consumer);
    }

    /// 累计字节与逐条求和的账目对账(测试缝:直接读台账内部)。
    fn assert_bytes_reconciled(l: &ParserCreditLedger) {
        let g = l.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut global = 0u64;
        for (id, s) in g.sessions.iter() {
            assert_eq!(
                s.outstanding_bytes,
                s.recount_outstanding_bytes(),
                "session {id} 的累计字节必须等于逐条求和"
            );
            global += s.outstanding_bytes;
        }
        assert_eq!(g.global_bytes, global, "全局字节必须等于各会话累计之和");
        assert_eq!(
            g.global_frames,
            g.sessions
                .values()
                .map(|s| s.outstanding.len() as u64)
                .sum::<u64>(),
            "全局帧数必须等于各会话 outstanding 条数之和"
        );
    }

    /// 生产预算的具体值必须锁定(不能只查类型):512 KiB / 1024 帧 /
    /// 16 MiB / 16384 帧。snapshot 与构造器两处同源。
    #[test]
    fn production_budgets_are_the_approved_concrete_values() {
        let approved = CreditBudgets {
            per_session_bytes: 512 * 1024,
            per_session_frames: 1024,
            global_bytes: 16 * 1024 * 1024,
            global_frames: 16384,
        };
        assert_eq!(CreditBudgets::PRODUCTION, approved);
        assert_eq!(
            ParserCreditLedger::production().snapshot().budgets,
            approved
        );
        assert_eq!(ParserCreditLedger::default().snapshot().budgets, approved);
        // 小预算台账不得被误判成生产预算。
        assert_ne!(ledger().snapshot().budgets, approved);
    }

    /// 突发唤醒下字节累计必须始终与逐条求和一致(reserve / ack /
    /// reset / close 四条路径都维护同一份累计值)。
    #[test]
    fn outstanding_byte_cache_tracks_every_ledger_mutation() {
        let l = ledger();
        setup_session(&l, "s1", "c1");
        for bytes in [10u64, 20, 5, 1] {
            reserve(&l, "s1", bytes);
            assert_bytes_reconciled(&l);
        }
        l.ack(
            "s1",
            "c1",
            &[AckRange {
                start_seq: 2,
                end_seq: 3,
                raw_bytes: 25,
            }],
        )
        .unwrap();
        assert_bytes_reconciled(&l);
        // 错误字节和 / 缺 seq 的 ACK 零释放,累计值不得漂移。
        assert!(l
            .ack(
                "s1",
                "c1",
                &[AckRange {
                    start_seq: 1,
                    end_seq: 1,
                    raw_bytes: 11,
                }],
            )
            .is_err());
        assert_bytes_reconciled(&l);
        l.ack(
            "s1",
            "c1",
            &[AckRange {
                start_seq: 99,
                end_seq: 99,
                raw_bytes: 1,
            }],
        )
        .unwrap();
        assert_bytes_reconciled(&l);
        l.reset("s1", "c1");
        assert_bytes_reconciled(&l);
        reserve(&l, "s1", 7);
        assert_bytes_reconciled(&l);
        l.close_session("s1");
        assert_bytes_reconciled(&l);
    }

    /// 单 range 帧上限与 per-session 帧预算是同一口径(2026-11-16,#187
    /// review):两处都是「一个 ACK 里能出现的帧数上界」,任一侧单独变动
    /// 都会让前端合法拆包被整单拒绝。前端 `PARSER_ACK_FRAME_LIMIT` 另有
    /// TS 侧 tripwire 同时锁这两个值。
    #[test]
    fn single_range_cap_matches_session_frame_budget() {
        assert_eq!(
            ACK_RANGE_MAX_FRAMES,
            CreditBudgets::PRODUCTION.per_session_frames
        );
        // 边界:恰好 ACK_RANGE_MAX_FRAMES 帧的单 range 放行,多 1 帧拒绝。
        let l = ParserCreditLedger::new(CreditBudgets {
            per_session_bytes: 16 * 1024 * 1024,
            per_session_frames: ACK_RANGE_MAX_FRAMES + 1,
            global_bytes: 16 * 1024 * 1024,
            global_frames: 16 * 1024 * 1024,
        });
        setup_session(&l, "s1", "c1");
        for _ in 0..(ACK_RANGE_MAX_FRAMES + 1) {
            reserve(&l, "s1", 1);
        }
        let fits = l.ack(
            "s1",
            "c1",
            &[AckRange {
                start_seq: 1,
                end_seq: ACK_RANGE_MAX_FRAMES,
                raw_bytes: ACK_RANGE_MAX_FRAMES,
            }],
        );
        assert_eq!(fits.unwrap().released_frames, ACK_RANGE_MAX_FRAMES);
        assert_eq!(
            l.ack(
                "s1",
                "c1",
                &[AckRange {
                    start_seq: 1,
                    end_seq: ACK_RANGE_MAX_FRAMES + 1,
                    raw_bytes: ACK_RANGE_MAX_FRAMES + 1,
                }],
            )
            .unwrap_err(),
            ACK_RANGE_SPAN_EXCEEDS_LIMIT
        );
    }

    /// 整单 ACK 的 range 条数 / 总帧数以 per-session 帧预算为上界:
    /// 边界值放行,超限整单零释放(固定短码,不回显调用方数值)。
    #[test]
    fn ack_batch_is_capped_at_per_session_frame_budget() {
        let l = ledger(); // per-session 4 帧
        setup_session(&l, "s1", "c1");
        for _ in 0..4 {
            reserve(&l, "s1", 1);
        }
        // 边界:4 条单帧 range(总帧数 4)。
        let exact: Vec<AckRange> = (1..=4)
            .map(|seq| AckRange {
                start_seq: seq,
                end_seq: seq,
                raw_bytes: 1,
            })
            .collect();
        let receipt = l.ack("s1", "c1", &exact).unwrap();
        assert_eq!(receipt.released_frames, 4);
        assert_bytes_reconciled(&l);

        // 超限 1:5 条 range(即使都指向同一已释放 seq)整单零释放。
        for _ in 0..4 {
            reserve(&l, "s1", 1);
        }
        let before = l.snapshot().global_bytes;
        let too_many: Vec<AckRange> = (5..=9)
            .map(|seq| AckRange {
                start_seq: seq,
                end_seq: seq,
                raw_bytes: 1,
            })
            .collect();
        assert_eq!(
            l.ack("s1", "c1", &too_many).unwrap_err(),
            ACK_BATCH_TOO_MANY_RANGES
        );
        assert_eq!(l.snapshot().global_bytes, before, "超限整单零释放");

        // 超限 2:条数合法但总帧数超过预算(单个 5 帧 range)。
        assert_eq!(
            l.ack(
                "s1",
                "c1",
                &[AckRange {
                    start_seq: 5,
                    end_seq: 9,
                    raw_bytes: 5,
                }],
            )
            .unwrap_err(),
            ACK_BATCH_TOO_MANY_FRAMES
        );
        assert_eq!(l.snapshot().global_bytes, before, "超帧整单零释放");
        assert_bytes_reconciled(&l);
    }

    /// 生产预算下 1025 条 range 必须整单拒绝(单条 range 的 1024 帧
    /// 上限之外,整单条数同样有闸),锁不被海量 range 放大。
    #[test]
    fn production_ack_rejects_range_count_over_budget_without_releasing() {
        let l = ParserCreditLedger::production();
        l.register_session("s1");
        l.reset("s1", "c1");
        assert_eq!(reserve(&l, "s1", 4), 1);
        let over: Vec<AckRange> = (1..=1025)
            .map(|seq| AckRange {
                start_seq: seq,
                end_seq: seq,
                raw_bytes: 4,
            })
            .collect();
        assert_eq!(
            l.ack("s1", "c1", &over).unwrap_err(),
            ACK_BATCH_TOO_MANY_RANGES
        );
        assert_eq!(l.snapshot().global_bytes, 4);
        // 单 range 仍按精确范围释放(闸不影响正常形态)。
        let ok = l
            .ack(
                "s1",
                "c1",
                &[AckRange {
                    start_seq: 1,
                    end_seq: 1,
                    raw_bytes: 4,
                }],
            )
            .unwrap();
        assert_eq!(ok.released_bytes, 4);
    }

    #[test]
    fn reserve_assigns_monotonic_seq_per_session() {
        let l = ledger();
        setup_session(&l, "s1", "c1");
        assert_eq!(reserve(&l, "s1", 10), 1);
        assert_eq!(reserve(&l, "s1", 10), 2);
        assert_eq!(reserve(&l, "s1", 10), 3);
        let snap = l.snapshot();
        assert_eq!(snap.sessions["s1"].next_seq, 4);
        assert_eq!(snap.sessions["s1"].outstanding_frames, 3);
        assert_eq!(snap.global_frames, 3);
    }

    #[test]
    fn reserve_blocks_at_exact_per_session_byte_limit_and_resumes_on_ack() {
        let l = Arc::new(ledger());
        setup_session(&l, "s1", "c1");
        // 3 × 20B = 60B ≤ 64B;等待线程再预留 10B → 70B > 64B 阻塞。
        for _ in 0..3 {
            reserve(&l, "s1", 20);
        }
        let l2 = l.clone();
        let waits = l.reserve_wait_count();
        let waiter = std::thread::spawn(move || l2.reserve("s1", 10));
        assert!(
            l.wait_for_reserve_waits(waits + 1, Duration::from_secs(5)),
            "reserve beyond per-session byte budget must block"
        );
        assert!(!waiter.is_finished(), "blocked reserve must not return");
        // ACK 20B(ack 前先确认在账)→ 唤醒 → 等待者拿到 seq 4
        //(40B + 10B = 50B ≤ 64B)。
        l.ack(
            "s1",
            "c1",
            &[AckRange {
                start_seq: 1,
                end_seq: 1,
                raw_bytes: 20,
            }],
        )
        .unwrap();
        let outcome = waiter.join().unwrap();
        assert_eq!(outcome, ReserveOutcome::Reserved(4));
        assert_eq!(l.snapshot().sessions["s1"].outstanding_bytes, 50); // 20*2+10
    }

    #[test]
    fn reserve_blocks_at_exact_per_session_frame_limit() {
        let l = Arc::new(ledger());
        setup_session(&l, "s1", "c1");
        for _ in 0..4 {
            reserve(&l, "s1", 1);
        }
        let l2 = l.clone();
        let waits = l.reserve_wait_count();
        let waiter = std::thread::spawn(move || l2.reserve("s1", 1));
        assert!(
            l.wait_for_reserve_waits(waits + 1, Duration::from_secs(5)),
            "5th outstanding frame must block at per-session frame budget"
        );
        l.ack(
            "s1",
            "c1",
            &[AckRange {
                start_seq: 2,
                end_seq: 2,
                raw_bytes: 1,
            }],
        )
        .unwrap();
        assert_eq!(waiter.join().unwrap(), ReserveOutcome::Reserved(5));
    }

    #[test]
    fn reserve_blocks_at_global_budget_and_other_session_close_wakes() {
        let l = Arc::new(ledger());
        // 4 个会话各 4×16B = 64B(同时打满各自 per-session 字节/帧预算),
        // 合计 256B = global 字节 cap、16 帧 = global 帧 cap。
        for name in ["s1", "s2", "s3", "s4"] {
            setup_session(&l, name, "c1");
            for _ in 0..4 {
                reserve(&l, name, 16);
            }
        }
        assert_eq!(l.snapshot().global_bytes, 256);
        // s5 的首帧:per-session 空(≤64B)但 global 已满 → 阻塞。
        setup_session(&l, "s5", "c1");
        let l2 = l.clone();
        let waits = l.reserve_wait_count();
        let waiter = std::thread::spawn(move || l2.reserve("s5", 16));
        assert!(
            l.wait_for_reserve_waits(waits + 1, Duration::from_secs(5)),
            "global byte saturation must block new reservations"
        );
        // 关闭 s1(归还 64B / 4 帧)→ s5 的等待者被唤醒。
        l.close_session("s1");
        assert_eq!(waiter.join().unwrap(), ReserveOutcome::Reserved(1));
        // 256B - s1(64B) + s5(16B) = 208B。
        assert_eq!(l.snapshot().global_bytes, 208);
        assert_eq!(l.snapshot().sessions["s5"].outstanding_frames, 1);
    }

    #[test]
    fn reserve_returns_closed_after_close_and_never_resurrects() {
        let l = Arc::new(ledger());
        setup_session(&l, "s1", "c1");
        reserve(&l, "s1", 10);
        let l2 = l.clone();
        // 10B + 60B = 70B > 64B per-session 字节预算 → 阻塞在 condvar。
        let waits = l.reserve_wait_count();
        let waiter = std::thread::spawn(move || l2.reserve("s1", 60));
        assert!(l.wait_for_reserve_waits(waits + 1, Duration::from_secs(5)));
        assert!(!waiter.is_finished());
        l.close_session("s1");
        assert_eq!(waiter.join().unwrap(), ReserveOutcome::Closed);
        // 关闭后会话彻底消失:再 reserve 立即 Closed,不重新建账。
        assert_eq!(l.reserve("s1", 1), ReserveOutcome::Closed);
        assert!(!l.snapshot().sessions.contains_key("s1"));
    }

    #[test]
    fn close_returns_credit_exactly_once() {
        let l = ledger();
        setup_session(&l, "s1", "c1");
        reserve(&l, "s1", 10);
        reserve(&l, "s1", 20);
        assert_eq!(l.snapshot().global_bytes, 30);
        l.close_session("s1");
        assert_eq!(l.snapshot().global_bytes, 0);
        assert_eq!(l.snapshot().global_frames, 0);
        // 幂等:二次 close 不报错、不产生负账。
        l.close_session("s1");
        assert_eq!(l.snapshot().global_bytes, 0);
    }

    #[test]
    fn ack_releases_exact_range_credit() {
        let l = ledger();
        setup_session(&l, "s1", "c1");
        reserve(&l, "s1", 10); // seq 1
        reserve(&l, "s1", 20); // seq 2
        reserve(&l, "s1", 5); // seq 3
        let receipt = l
            .ack(
                "s1",
                "c1",
                &[AckRange {
                    start_seq: 1,
                    end_seq: 2,
                    raw_bytes: 30,
                }],
            )
            .unwrap();
        assert_eq!(receipt.released_bytes, 30);
        assert_eq!(receipt.released_frames, 2);
        let snap = l.snapshot();
        assert_eq!(snap.sessions["s1"].outstanding_bytes, 5);
        assert_eq!(snap.global_bytes, 5);
    }

    #[test]
    fn duplicate_or_partially_present_ack_releases_nothing() {
        let l = ledger();
        setup_session(&l, "s1", "c1");
        reserve(&l, "s1", 10); // seq 1
        reserve(&l, "s1", 10); // seq 2
        let full = AckRange {
            start_seq: 1,
            end_seq: 2,
            raw_bytes: 20,
        };
        l.ack("s1", "c1", &[full]).unwrap();
        // duplicate(已全部移除)→ Ok 零释放。
        let dup = l.ack("s1", "c1", &[full]).unwrap();
        assert_eq!(dup.released_bytes, 0);
        assert_eq!(dup.released_frames, 0);
        // partially present(seq 2 已不在账)→ Ok 零释放(重连竞争
        // 正常形态,非错误)。
        let partial = l.ack(
            "s1",
            "c1",
            &[AckRange {
                start_seq: 2,
                end_seq: 3,
                raw_bytes: 10,
            }],
        );
        assert!(partial.is_ok());
        assert_eq!(partial.unwrap().released_bytes, 0);
        assert_eq!(l.snapshot().global_bytes, 0);
    }

    #[test]
    fn wrong_byte_sum_ack_releases_nothing() {
        let l = ledger();
        setup_session(&l, "s1", "c1");
        reserve(&l, "s1", 10); // seq 1
        let err = l.ack(
            "s1",
            "c1",
            &[AckRange {
                start_seq: 1,
                end_seq: 1,
                raw_bytes: 11, // 实际 10
            }],
        );
        assert!(err.is_err());
        assert_eq!(
            l.snapshot().global_bytes,
            10,
            "wrong sum must release nothing"
        );
    }

    #[test]
    fn wrong_consumer_ack_releases_nothing_and_is_not_an_error() {
        let l = ledger();
        setup_session(&l, "s1", "c-new");
        reserve(&l, "s1", 10);
        let receipt = l
            .ack(
                "s1",
                "c-old",
                &[AckRange {
                    start_seq: 1,
                    end_seq: 1,
                    raw_bytes: 10,
                }],
            )
            .unwrap();
        assert_eq!(receipt.released_bytes, 0);
        assert_eq!(l.snapshot().global_bytes, 10);
    }

    #[test]
    fn whole_ack_is_atomic_across_ranges() {
        let l = ledger();
        setup_session(&l, "s1", "c1");
        reserve(&l, "s1", 10); // seq 1
        reserve(&l, "s1", 10); // seq 2
                               // range1 合法 + range2 字节和错 → 整单零释放。
        let err = l.ack(
            "s1",
            "c1",
            &[
                AckRange {
                    start_seq: 1,
                    end_seq: 1,
                    raw_bytes: 10,
                },
                AckRange {
                    start_seq: 2,
                    end_seq: 2,
                    raw_bytes: 999,
                },
            ],
        );
        assert!(err.is_err());
        assert_eq!(l.snapshot().global_bytes, 20, "atomic ack: all-or-nothing");
    }

    #[test]
    fn reset_clears_outstanding_sets_consumer_and_does_not_reset_seq() {
        let l = ledger();
        l.register_session("s1");
        reserve(&l, "s1", 10); // seq 1,consumer 尚未设
        reserve(&l, "s1", 10); // seq 2
        let outcome = l.reset("s1", "c1");
        assert_eq!(
            outcome,
            ResetOutcome::Released {
                bytes: 20,
                frames: 2,
                through_seq: 2,
            }
        );
        let snap = l.snapshot();
        assert_eq!(snap.global_bytes, 0);
        assert_eq!(snap.sessions["s1"].next_seq, 3, "reset must not reset seq");
        // reset 之后旧 seq 的 ACK 失配(不在账)。
        let stale = l
            .ack(
                "s1",
                "c1",
                &[AckRange {
                    start_seq: 1,
                    end_seq: 1,
                    raw_bytes: 10,
                }],
            )
            .unwrap();
        assert_eq!(stale.released_bytes, 0);
        // 新帧继续单调 seq。
        assert_eq!(reserve(&l, "s1", 5), 3);
        // 同 consumer 重复 reset:清掉这期间新预留的帧,恰好归还一次
        //(5B/1 帧);再次 reset 才真正零归还(幂等)。
        assert_eq!(
            l.reset("s1", "c1"),
            ResetOutcome::Released {
                bytes: 5,
                frames: 1,
                through_seq: 3,
            }
        );
        assert_eq!(
            l.reset("s1", "c1"),
            ResetOutcome::Released {
                bytes: 0,
                frames: 0,
                through_seq: 3,
            }
        );
    }

    #[test]
    fn new_consumer_invalidates_old_consumer_acks() {
        let l = ledger();
        setup_session(&l, "s1", "c-old");
        reserve(&l, "s1", 10); // seq 1
        l.reset("s1", "c-new");
        // 旧 consumer 的 ACK 对新 consumer 台账零释放。
        let old = l
            .ack(
                "s1",
                "c-old",
                &[AckRange {
                    start_seq: 1,
                    end_seq: 1,
                    raw_bytes: 10,
                }],
            )
            .unwrap();
        assert_eq!(old.released_bytes, 0);
        // 新 consumer ACK 同一 seq 同样失配(reset 已清账)。
        let new_consumer = l
            .ack(
                "s1",
                "c-new",
                &[AckRange {
                    start_seq: 1,
                    end_seq: 1,
                    raw_bytes: 10,
                }],
            )
            .unwrap();
        assert_eq!(new_consumer.released_bytes, 0);
        // reset 释放过信用 → 新 reserve 不阻塞。
        assert_eq!(reserve(&l, "s1", 60), 2);
    }

    #[test]
    fn reset_on_unknown_session_is_idempotent_noop() {
        let l = ledger();
        assert_eq!(l.reset("ghost", "c1"), ResetOutcome::UnknownSession);
        assert_eq!(l.reset("ghost", "c1"), ResetOutcome::UnknownSession);
        assert!(!l.snapshot().sessions.contains_key("ghost"));
    }

    #[test]
    fn ack_on_unknown_session_releases_nothing() {
        let l = ledger();
        let receipt = l
            .ack(
                "ghost",
                "c1",
                &[AckRange {
                    start_seq: 1,
                    end_seq: 1,
                    raw_bytes: 10,
                }],
            )
            .unwrap();
        assert_eq!(receipt.released_bytes, 0);
    }

    #[test]
    fn ack_range_span_capped_at_1024_frames() {
        let l = ledger();
        setup_session(&l, "s1", "c1");
        reserve(&l, "s1", 1);
        let err = l.ack(
            "s1",
            "c1",
            &[AckRange {
                start_seq: 1,
                end_seq: 1025,
                raw_bytes: 1,
            }],
        );
        assert!(err.is_err());
        assert_eq!(l.snapshot().global_bytes, 1);
    }

    #[test]
    fn waiting_reserves_do_not_starve_after_reset_wakeup() {
        let l = Arc::new(ledger());
        setup_session(&l, "s1", "c1");
        // 3×20=60 ≤ 64B;第 4 帧由下方线程承担(阻塞在 per-session 字节上限)。
        for _ in 0..3 {
            reserve(&l, "s1", 20);
        }
        let l2 = l.clone();
        let waits = l.reserve_wait_count();
        let waiter = std::thread::spawn(move || l2.reserve("s1", 10));
        assert!(l.wait_for_reserve_waits(waits + 1, Duration::from_secs(5)));
        l.reset("s1", "c1");
        // next_seq 在等待前是 4(3 帧已预留,seq 4 未分配过)→ 等待者
        // 拿到 4;reset 不复位 seq。
        assert_eq!(waiter.join().unwrap(), ReserveOutcome::Reserved(4));
        assert_eq!(l.snapshot().sessions["s1"].next_seq, 5);
    }

    #[test]
    fn reset_watermark_protects_post_reset_credit_and_full_window_recovers() {
        let l = Arc::new(ledger());
        l.register_session("s1");
        assert_eq!(reserve(&l, "s1", 64), 1);
        let l2 = l.clone();
        let waiter = std::thread::spawn(move || l2.reserve("s1", 64));
        let outcome = l.reset("s1", "c1");
        assert_eq!(
            outcome,
            ResetOutcome::Released {
                bytes: 64,
                frames: 1,
                through_seq: 1,
            }
        );
        assert_eq!(waiter.join().unwrap(), ReserveOutcome::Reserved(2));
        assert_eq!(l.snapshot().global_bytes, 64);

        // reset 前旧 seq 与 reset 后新 seq 混批必须整单拒绝;水位后的
        // 新信用仍需由前端独立 ACK,不能随 reset 回执被删除。
        let mixed = l
            .ack(
                "s1",
                "c1",
                &[AckRange {
                    start_seq: 1,
                    end_seq: 2,
                    raw_bytes: 128,
                }],
            )
            .unwrap();
        assert_eq!(mixed.released_bytes, 0);
        assert_eq!(l.snapshot().global_bytes, 64);
        let acked = l
            .ack(
                "s1",
                "c1",
                &[AckRange {
                    start_seq: 2,
                    end_seq: 2,
                    raw_bytes: 64,
                }],
            )
            .unwrap();
        assert_eq!(acked.released_bytes, 64);
        assert_eq!(l.snapshot().global_bytes, 0);
        assert_eq!(reserve(&l, "s1", 64), 3);
    }

    #[test]
    fn register_session_is_idempotent_and_preserves_seq() {
        let l = ledger();
        l.register_session("s1");
        reserve(&l, "s1", 1);
        l.register_session("s1"); // 重复登记不得重置 seq/清账
        assert_eq!(reserve(&l, "s1", 1), 2);
        assert_eq!(l.snapshot().sessions["s1"].outstanding_frames, 2);
    }
}

// ─── T6 fix round 1 (2026-11-12): ACK range 形状校验硬ening ──────────────
//
// 独立 review Critical:start_seq=0 可通过旧校验;start=0/end=u64::MAX 时
// span 的 `end-start+1` 在 debug panic、release wrap 为 0 并绕过
// span>1024;随后 `for seq in start..=end` 不提前退出,可在持有全局
// Mutex 时迭代近 2^64 次,冻结全部 PTY。以下 RED/GREEN 锁:
// start_seq==0 直接 Err;span 用 checked arithmetic(两种 profile
// 语义一致);存在性首缺即退(duplicate/stale 快路径);malformed
// 整单零释放且锁立即可用。
#[cfg(test)]
mod shape_validation_tests {
    use super::*;

    fn ledger() -> ParserCreditLedger {
        ParserCreditLedger::new(CreditBudgets {
            per_session_bytes: 64,
            per_session_frames: 4,
            global_bytes: 256,
            global_frames: 16,
        })
    }

    fn setup(l: &ParserCreditLedger) {
        l.register_session("s1");
        l.reset("s1", "c1");
    }

    #[test]
    fn ack_range_shape_validation_rejects_start_seq_zero() {
        let l = ledger();
        setup(&l);
        assert!(matches!(l.reserve("s1", 10), ReserveOutcome::Reserved(1)));
        let err = l.ack(
            "s1",
            "c1",
            &[AckRange {
                start_seq: 0,
                end_seq: 0,
                raw_bytes: 0,
            }],
        );
        assert!(err.is_err(), "start_seq=0 必须 reject");
        assert_eq!(l.snapshot().global_bytes, 10, "malformed 整单零释放");
        // 锁可用:同一 ledger 继续正常服务。
        let ok = l
            .ack(
                "s1",
                "c1",
                &[AckRange {
                    start_seq: 1,
                    end_seq: 1,
                    raw_bytes: 10,
                }],
            )
            .unwrap();
        assert_eq!(ok.released_bytes, 10);
        assert!(matches!(l.reserve("s1", 5), ReserveOutcome::Reserved(2)));
    }

    #[test]
    fn ack_range_shape_validation_rejects_overflowing_span() {
        // (1, u64::MAX):旧实现 debug panic / release wrap 为 0 绕过
        // span>1024。checked arithmetic 两种 profile 都返回 Err。
        let l = ledger();
        setup(&l);
        let err = l.ack(
            "s1",
            "c1",
            &[AckRange {
                start_seq: 1,
                end_seq: u64::MAX,
                raw_bytes: 0,
            }],
        );
        assert!(err.is_err(), "overflow span 必须 reject(不 panic)");
        assert_eq!(l.snapshot().global_bytes, 0);
        // 锁未被长时间持有:reserve 立即返回。
        assert!(matches!(l.reserve("s1", 5), ReserveOutcome::Reserved(1)));
    }

    #[test]
    fn ack_range_shape_validation_rejects_exact_report_case_start_zero_max_end() {
        // review 原文案例:start_seq=0, end_seq=18446744073709551615。
        let l = ledger();
        setup(&l);
        let err = l.ack(
            "s1",
            "c1",
            &[AckRange {
                start_seq: 0,
                end_seq: u64::MAX,
                raw_bytes: 0,
            }],
        );
        assert!(err.is_err(), "(0, u64::MAX) 必须 reject");
        assert!(matches!(l.reserve("s1", 5), ReserveOutcome::Reserved(1)));
    }

    #[test]
    fn ack_shape_helper_uses_checked_arithmetic_in_both_profiles() {
        // 直接锁形状计算:debug/release 语义一致(无 panic / wrap)。
        assert!(validate_ack_range_shape(&AckRange {
            start_seq: 0,
            end_seq: 0,
            raw_bytes: 0,
        })
        .is_err());
        assert!(validate_ack_range_shape(&AckRange {
            start_seq: 0,
            end_seq: u64::MAX,
            raw_bytes: 0,
        })
        .is_err());
        assert!(validate_ack_range_shape(&AckRange {
            start_seq: 1,
            end_seq: u64::MAX,
            raw_bytes: 0,
        })
        .is_err());
        assert!(validate_ack_range_shape(&AckRange {
            start_seq: 5,
            end_seq: 4,
            raw_bytes: 0,
        })
        .is_err());
        assert_eq!(
            validate_ack_range_shape(&AckRange {
                start_seq: 1,
                end_seq: 1024,
                raw_bytes: 0,
            })
            .unwrap(),
            1024
        );
        assert!(validate_ack_range_shape(&AckRange {
            start_seq: 1,
            end_seq: 1025,
            raw_bytes: 0,
        })
        .is_err());
    }

    #[test]
    fn ack_first_missing_seq_returns_zero_and_keeps_siblings() {
        // 快路径:存在性首缺即退,不遍历全 range、不动兄弟 seq;
        // duplicate/stale 与正常 ACK 走同一条锁路径。
        let l = ledger();
        setup(&l);
        assert!(matches!(l.reserve("s1", 10), ReserveOutcome::Reserved(1)));
        assert!(matches!(l.reserve("s1", 10), ReserveOutcome::Reserved(2)));
        // 首缺(3 从未存在)→ Ok 零释放。
        let miss = l
            .ack(
                "s1",
                "c1",
                &[AckRange {
                    start_seq: 3,
                    end_seq: 5,
                    raw_bytes: 30,
                }],
            )
            .unwrap();
        assert_eq!(miss.released_frames, 0);
        assert_eq!(l.snapshot().global_bytes, 20, "兄弟 seq 保持 lease");
        // duplicate(1 已移除)→ Ok 零释放,锁可用。
        l.ack(
            "s1",
            "c1",
            &[AckRange {
                start_seq: 1,
                end_seq: 1,
                raw_bytes: 10,
            }],
        )
        .unwrap();
        let dup = l
            .ack(
                "s1",
                "c1",
                &[AckRange {
                    start_seq: 1,
                    end_seq: 2,
                    raw_bytes: 20,
                }],
            )
            .unwrap();
        assert_eq!(dup.released_bytes, 0);
        // 正常 ACK 仍精确释放。
        let ok = l
            .ack(
                "s1",
                "c1",
                &[AckRange {
                    start_seq: 2,
                    end_seq: 2,
                    raw_bytes: 10,
                }],
            )
            .unwrap();
        assert_eq!(ok.released_bytes, 10);
        assert_eq!(l.snapshot().global_bytes, 0);
    }
}

#[cfg(test)]
#[path = "parser_credit_test.rs"]
mod suspend_tests;
