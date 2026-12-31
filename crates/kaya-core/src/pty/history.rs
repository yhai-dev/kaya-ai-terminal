// crates/kaya-core/src/pty/history.rs
//
//! Per-tab cleaned terminal history for the LLM `terminal_read` tool.
//!
//! The Tauri dispatcher (`src-tauri/src/pty_tauri.rs::create_shell_session`)
//! feeds every PTY output chunk into one `TerminalHistoryEntry` per tab.
//! Chunks pass through a stateful ANSI stripper (escape sequences and
//! incomplete UTF-8 tails may straddle chunk boundaries — the cleaner
//! carries the残段 across `feed` calls). While the shell is in the
//! alternate screen (`?1049h` … `?1049l`, i.e. vim / lazygit / htop /
//! AI CLI TUIs), the ring buffer stays paused and the chunks instead
//! feed a vt100-backed `ScreenGrid` (see `screen.rs`) so
//! `terminal_read` can return a live screen snapshot (P0, 2026-08-16,
//! spec `docs/superpowers/specs/2026-08-16-chat-tui-orchestration-design.md`).
//!
//! Privacy: this buffer NEVER leaves the process and is never written
//! to disk. The only consumer is `llm::tools::terminal_read`, which
//! scrubs the text through `llm::scrub::scrub_text` before it reaches
//! the LLM (see spec
//! `docs/superpowers/specs/2026-08-09-terminal-read-tool-design.md` §5).

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use crate::pty::screen::{ScreenGrid, ScreenPanic, ScreenSnapshot};

/// Per-tab ring buffer capacity. Tail-only: overflow drops whole lines
/// from the head.
pub const HISTORY_CAP_BYTES: usize = 64 * 1024;

/// Shared store: tab_id → `Arc<Mutex<entry>>`(per-entry 锁)。
/// Defined in kaya-core so both the Tauri writer side (dispatcher)
/// and the LLM reader side (`terminal_read` tool) can hold an `Arc`
/// without a src-tauri ← kaya-core dependency. `std::sync::Mutex`
/// (not tokio): the dispatcher thread is synchronous.
///
/// 锁粒度(2026-10-04,性能修复 C3):entry 各自带一把 Mutex,map 锁只
/// 用于查/插/删句柄。此前 HashMap 直接放 entry,dispatcher 在持全局
/// map 锁期间跑 feed 的 vt100 解析(64KiB chunk 可达数 ms),任一 tab
/// 的高频输出会阻塞所有 tab 的读者(terminal_read / watcher / remote
/// sink / IM channels)。
///
/// 锁序不变量:**永不持 map 锁等 entry 锁**。统一模式:map 锁内只
/// clone `Arc<Mutex<TerminalHistoryEntry>>` 出来(见
/// [`get_history_entry`])→ 立即 drop map guard → 再 lock 单个
/// entry;需要遍历的读者在 map 锁内 clone 出
/// `Vec<(String, Arc<Mutex<_>>)>` 快照,drop 后逐个 lock。entry 锁
/// 之间互斥即可,无顺序要求;entry → grid 方向不变(见
/// `TerminalHistoryEntry::grid` 注释)。
pub type TerminalHistoryStore = Arc<Mutex<HashMap<String, Arc<Mutex<TerminalHistoryEntry>>>>>;

pub fn new_terminal_history_store() -> TerminalHistoryStore {
    Arc::new(Mutex::new(HashMap::new()))
}

/// 取某 tab 的 entry 句柄(map 锁只持有到 clone Arc 为止;
/// 调用方之后在 map 锁外 lock entry —— 锁序不变量:
/// 永不持 map 锁等 entry 锁)。
pub fn get_history_entry(
    store: &TerminalHistoryStore,
    tab_id: &str,
) -> Option<Arc<Mutex<TerminalHistoryEntry>>> {
    store
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(tab_id)
        .cloned()
}

/// 测试专用 helper:向共享 store 注入一段终端文本,走与生产写入侧
/// (pty_tauri dispatcher 的 `entry.feed(chunk)`)完全相同的 feed 路
/// 径 —— ANSI 清洗 / alt-screen 扫描 / 常驻网格全部生效。entry 缺失
/// 时新建(alive=true),与 `create_shell_session` 建 entry 的语义一致。
/// 用途:跨模块测试(channels::inbound 等)预置「共享 store 里有画面」
/// 的场景,验证 reader 侧工具确实读的是注入的那份 store。
#[cfg(test)]
pub fn feed_test_screen(store: &TerminalHistoryStore, tab_id: &str, text: &str) {
    // 与生产写入侧(pty_tauri dispatcher)同路径:map 锁只到取出/新建
    // entry 句柄为止,feed 在 map 锁外的 entry 锁内做(锁序不变量:
    // 不持 map 锁等 entry 锁)。
    let entry = {
        let mut g = store.lock().unwrap();
        g.entry(tab_id.to_string())
            .or_insert_with(|| {
                Arc::new(Mutex::new(TerminalHistoryEntry::new(Arc::new(
                    AtomicBool::new(true),
                ))))
            })
            .clone()
    };
    let _ = entry.lock().unwrap().feed(text.as_bytes());
}

/// Stateful ANSI/escape stripper + 最小行覆写模拟。
///
/// 为什么不再是纯字节过滤(2026-09-17,E54,隐私):zsh ZLE 对超出
/// 终端宽度的命令回显用「最后一列空格提交折行 + \r + ESC[K + 重写
/// 残段」的光标寻址序列折行(真实 PTY 捕获实测),bracketed-paste
/// 回显首字符则是 `p\x08printf` 这种退格覆写。纯字节过滤
/// (\r→\n、ESC 序列直接丢弃)把这些重绘字节变成换行/碎片:回显
/// 行里的 16 位卡号被切成不连续片段(如 `4111111` / `1` /
/// `111111111`),credit-card 正则(要求 13-19 位连续数字 + Luhn,
/// 见 llm/scrub.rs)无法命中,secret 以原文穿过 scrub 泄漏给 LLM。
/// 因此采集层必须还原文本在真实屏幕上的形态:维护当前行缓冲,
/// `\r` 回当前【屏幕行】行首(后续字符覆写)、`ESC[K`/`ESC[0K`
/// (EL)清到行尾、`\x08` 退格一格、写满 cols 列后 deferred wrap
/// (下一可打印字符才落入下一屏幕行;折行只是显示层的,逻辑行缓冲
/// 直接续写不插换行 —— 否则 secret 仍会在折行点被切碎)。
///
/// v2.3.3 review R1(2026-09-18):行模型从「字节 + 字节列」改为
/// 「字符 + 显示宽度」双轨。旧模型把字节下标当显示列用,折行点 /
/// `\r` 行首 / `\x08` 退格全部按字节对齐 —— 含 CJK(3 字节=2 列)
/// 的行全部错位:E54 的 secret 重拼对中文场景(本项目主用户群)
/// 仍失效,且单字节覆写可能落在多字节码点中间,留下真实终端已
/// 擦除的 secret 残留。现在折行与行首一律按 unicode-width 的
/// 显示列计算(`\t` 维持 1 列的旧语义),跨 chunk 的 UTF-8 残段由
/// `text_run` 缓冲等补齐,只有真正无效的字节才 lossy 成 U+FFFD。
///
/// 其余仍是 KISS(与原决策一致,见 spec §4.1):不模拟完整屏幕、
/// 不处理 CUP 等绝对光标寻址 —— 全屏/inline TUI 的画面还原由
/// vt100 ScreenGrid 负责(见 screen.rs),ring buffer 只需要把
/// 行内重绘拼回真实文本。EL 只识别「清到行尾」的 `ESC[K`/`ESC[0K`
/// (v2.3.3 review R2-5):`\x1b[1K`/`\x1b[2K`/`\x1b[J` 不匹配、整条
/// 丢弃且不截缓冲 —— 方向是过度保留(scrub 照跑,不增泄漏面),但
/// terminal_read 可能展示屏幕上已被其它工具擦除的内容。
struct AnsiCleaner {
    /// 跨 feed 的未完转义序列残段。
    pending: Vec<u8>,
    /// 可打印字节的累积缓冲:flush_text 时按 UTF-8 解码成 char 写入
    /// 行缓冲,解码不了的尾部(跨 chunk 的码点残段)留在里面等下一
    /// 个 chunk 补齐(v2.3.3 review R1:行缓冲改 char 模型后,码点
    /// 残段不能再靠字节缓冲天然滞留,需显式缓冲)。
    text_run: Vec<u8>,
    /// 当前未提交行(尚无 \n)的字符缓冲。
    line: Vec<char>,
    /// 与 line 并行的每字符显示宽度(0/1/2,unicode-width 口径;
    /// `\t` 记 1,与旧字节模型同语义)。
    widths: Vec<u8>,
    /// 各【屏幕行】在行缓冲里的起始 char 下标(恒非空,首行恒 0)。
    /// `\r` 回到 row_starts.last();折行提交时按需追加。
    row_starts: Vec<usize>,
    /// 光标在 line 里的 char 下标。
    col: usize,
    /// 光标在当前屏幕行内的显示列(0-based,< cols)。
    rcol: usize,
    /// 终端宽度(列),来自 entry 的 set_size;用于折行点与
    /// 「当前屏幕行行首」的计算。NonZero:恒 >= 1。
    cols: std::num::NonZeroUsize,
    /// 行缓冲发生过头部丢弃(超 LINE_CAP_CHARS)。entry 据此置
    /// ever_truncated,与 buf 环形丢弃同一语义。
    line_truncated: bool,
}

/// 当前行缓冲上限(字符数):永不换行的输出(如 cat 无换行的大文件)
/// 在行覆写模拟下不再经过 buf 的 64 KiB 环形封顶,必须在行内同样封顶,
/// 否则单 tab 内存无界。超限时丢弃行首(与 buf 的 tail-only 语义
/// 一致:丢历史、留最新)。v2.3.3 review R1:单位从字节改为字符
/// (行缓冲是 Vec<char>,4B/char + widths 1B/char ≈ 5B/char,
/// 64 Ki chars ≈ 320 KiB 上界);丢弃改为摊还式 —— 见 put 尾部。
const LINE_CAP_CHARS: usize = 64 * 1024;

/// 行缓冲头部丢弃的摊还余量:超限时一次丢到 CAP - SLACK 而不是
/// 每字节丢 1(旧实现每字节 drain ≈64 KiB memmove,「cat 1MB 无
/// 换行行」≈3s 且全程持 history 全局锁,堵死所有 tab 的采集)。
/// 每 char 摊 O(1),余量保证常规退格/覆写不受影响。
const LINE_CAP_SLACK: usize = 4 * 1024;

impl Default for AnsiCleaner {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
            text_run: Vec::new(),
            line: Vec::new(),
            widths: Vec::new(),
            row_starts: vec![0],
            col: 0,
            rcol: 0,
            cols: std::num::NonZeroUsize::new(80).unwrap(),
            line_truncated: false,
        }
    }
}

impl AnsiCleaner {
    /// Feed raw PTY bytes; returns cleaned text of the lines committed
    /// during this feed (each ending in `\n`). The uncommitted current
    /// line stays in `self.line` and is exposed via `current_line()`.
    /// Rules (deliberate simplifications, locked by tests):
    /// - CSI (`ESC [` … final byte 0x40–0x7E), OSC (`ESC ]` … BEL or
    ///   `ESC \`), and other `ESC x` sequences are dropped — except EL
    ///   (`ESC[K` / `ESC[0K`), which erases to end of line.
    /// - `\r` returns to the start of the current SCREEN row (later
    ///   bytes overwrite); `\x08` backspaces one display column.
    /// - Control bytes other than `\n` / `\t` / `\r` / `\x08` are dropped.
    fn feed(&mut self, chunk: &[u8]) -> String {
        let mut data = std::mem::take(&mut self.pending);
        data.extend_from_slice(chunk);
        let mut committed = String::with_capacity(data.len());
        let mut i = 0;
        while i < data.len() {
            let b = data[i];
            if b == 0x1b {
                self.flush_text();
                // Incomplete escape at end of data → break, keep残段.
                match consume_escape(&data[i..]) {
                    Some(n) => {
                        self.apply_escape(&data[i..i + n]);
                        i += n;
                    }
                    None => break,
                }
                continue;
            }
            match b {
                b'\r' => {
                    self.flush_text();
                    self.carriage_return();
                }
                b'\n' => {
                    self.flush_text();
                    committed.extend(self.line.iter());
                    committed.push('\n');
                    self.line.clear();
                    self.widths.clear();
                    self.row_starts.clear();
                    self.row_starts.push(0);
                    self.col = 0;
                    self.rcol = 0;
                }
                0x08 => {
                    self.flush_text();
                    self.backspace();
                }
                // v2.3.3 review R2-1:\t 必须进 text_run(宽 1,与旧字节
                // 模型一致)。R1 重写时这条 arm 丢失,tab 落入 `_ => {}`
                // 被吞(TSV / echo -e "a\tb" 输出字符黏连)——回归。
                b'\t' => self.text_run.push(b),
                _ if b >= 0x20 => self.text_run.push(b),
                _ => {} // 其余控制字节丢弃(与旧行为一致)
            }
            i += 1;
        }
        // 尾部的可打印字节一并 flush:能解码的进行缓冲,解码不了的
        // 尾部(跨 chunk 的 UTF-8 码点残段)留在 text_run 里等补齐,
        // 只有真正无效的字节才 lossy 成 U+FFFD(与旧行为一致)。
        self.flush_text();
        // Unfinished escape sequence残段(一定在 data 尾部,流序保持)。
        self.pending.extend_from_slice(&data[i..]);
        committed
    }

    /// 把 text_run 里累积的可打印字节按 UTF-8 解码写入行缓冲。
    /// 解码不了的尾部(跨 chunk 码点残段)留在 text_run;非法字节
    /// 序列产 U+FFFD(宽 1)后跳过,继续解码其后内容。
    fn flush_text(&mut self) {
        let run = std::mem::take(&mut self.text_run);
        let mut rest: &[u8] = &run;
        while !rest.is_empty() {
            match std::str::from_utf8(rest) {
                Ok(s) => {
                    self.put_str(s);
                    rest = &[];
                }
                Err(e) => {
                    let valid = e.valid_up_to();
                    if valid > 0 {
                        // rest[..valid] 按定义是合法 UTF-8。
                        let s = std::str::from_utf8(&rest[..valid])
                            .expect("valid_up_to 前缀必为合法 UTF-8");
                        self.put_str(s);
                    }
                    let bad = match e.error_len() {
                        // 非法序列:一个 U+FFFD 顶替,跳过该序列继续。
                        Some(bad) => {
                            self.put_char('\u{FFFD}', 1);
                            bad
                        }
                        // 不完整的尾部:留到下一个 chunk 补齐。
                        None => {
                            self.text_run = rest[valid..].to_vec();
                            return;
                        }
                    };
                    rest = &rest[valid + bad..];
                }
            }
        }
    }

    fn put_str(&mut self, s: &str) {
        for c in s.chars() {
            self.put_char(c, char_width(c));
        }
    }

    /// 单个字符的显示宽度。`\t` 记 1(维持旧字节模型语义,不模拟
    /// tab stop);控制字符不会到达这里(feed 已过滤);其余按
    /// unicode-width 口径,零宽字符(组合符)记 0。
    /// 行首丢弃后(摊还 drain)光标的显示列语义可能漂移 ——
    /// line_truncated 已标记该行为降级状态,可接受。
    fn put_char(&mut self, c: char, w: usize) {
        // 折行提交(xterm deferred wrap 语义):当前字符放不进当前
        // 屏幕行的剩余列时,整体落入下一屏幕行(宽字符不跨行)。
        // 与旧字节模型的 `col.is_multiple_of(cols)` 等价(全 1 宽时),
        // 但按显示列计算,CJK 行的折行点才与真实终端一致。
        if self.rcol + w > self.cols.get() {
            // 重写场景(光标经 \r 回到早期行再写满)下边界已记录,
            // 不重复 push。
            if *self.row_starts.last().expect("row_starts 恒非空") != self.col {
                self.row_starts.push(self.col);
            }
            self.rcol = 0;
        }
        let appended = self.col == self.line.len();
        if appended {
            self.line.push(c);
            self.widths.push(w as u8);
        } else {
            // 行内覆写:原位替换(宽度不同的覆写允许近似 —— 与旧
            // 字节模型同精度,真实重绘序列写的是同宽内容)。
            self.rcol = self.rcol.saturating_sub(usize::from(self.widths[self.col]));
            self.line[self.col] = c;
            self.widths[self.col] = w as u8;
        }
        self.rcol += w;
        self.col += 1;
        // 行缓冲封顶(摊还式):只在尾部追加模式下才可能增长;超限
        // 一次性丢到 CAP - SLACK(v2.3.3 review R1:旧实现每字节
        // drain(..1),64 KiB 行每字节 memmove ~64 KiB,且 feed 全程
        // 持 history 全局锁,长行输出会堵死所有 tab 的采集)。
        if appended && self.line.len() > LINE_CAP_CHARS {
            let drop = self.line.len() - (LINE_CAP_CHARS - LINE_CAP_SLACK);
            self.line.drain(..drop);
            self.widths.drain(..drop);
            self.col = self.col.saturating_sub(drop);
            for rs in &mut self.row_starts {
                *rs = rs.saturating_sub(drop);
            }
            self.line_truncated = true;
        }
    }

    /// `\r`:回当前【屏幕行】行首(wrap pending 与否同落点:视觉
    /// 光标要么在该行尾、要么行内,行首都是 row_starts.last())。
    fn carriage_return(&mut self) {
        self.col = *self.row_starts.last().expect("row_starts 恒非空");
        self.rcol = 0;
    }

    /// `\x08`:退一个显示列(宽字符退 2 列、1 char)。屏幕行行首
    /// 与逻辑行行首都原地不动(xterm 默认无 reverse-wraparound;
    /// v2.3.3 review R1:旧实现无条件 col-1,折行行首会退进上一
    /// 行污染其尾部)。
    fn backspace(&mut self) {
        if self.col == 0 || self.col == *self.row_starts.last().expect("row_starts 恒非空") {
            return;
        }
        self.col -= 1;
        self.rcol = self.rcol.saturating_sub(usize::from(self.widths[self.col]));
    }

    /// 最小行覆写模拟只识别 EL(erase in line,清到行尾);其余
    /// 序列照旧丢弃(不模拟绝对光标寻址,见 struct 注释)。
    /// 截断点在光标处,被截掉的都在当前屏幕行尾,rcol 不受影响;
    /// 光标若经 \r 回到早期行,截断会连带削掉其后的屏幕行记录。
    fn apply_escape(&mut self, seq: &[u8]) {
        if seq == b"\x1b[K" || seq == b"\x1b[0K" {
            self.line.truncate(self.col);
            self.widths.truncate(self.col);
            while *self.row_starts.last().expect("row_starts 恒非空") > self.col {
                self.row_starts.pop();
            }
        }
    }

    /// 未提交行(尚无 \n 的当前行,如 shell 提示符行)的文本形态。
    fn current_line(&self) -> String {
        self.line.iter().collect()
    }

    /// 折行模拟用的终端宽度随 winsize 更新(与 entry.rows/cols 同源)。
    /// 已知瞬态:v2.3.3 review R1 —— 行缓冲内容按旧宽度构成,切换后
    /// 同一逻辑行内后续 \r 的行首计算按新宽度对旧内容,产生一次性的
    /// 单行错位(下一个 \n 提交后自愈);有界、可接受。
    fn set_cols(&mut self, cols: u16) {
        self.cols = std::num::NonZeroUsize::new(usize::from(cols).max(1)).unwrap();
    }

    /// alt-screen 期间喂进来的字节只为保持转义状态机同步,TUI 画面
    /// 字节不属于 ring buffer —— 行缓冲一并丢弃,否则离开 alt 后
    /// 第一个提交行会混入 TUI 残帧。text_run 一并清:TUI 字节不该
    /// 泄漏进 alt 之后的正常文本(转义残段 pending 保留,状态机同步)。
    fn discard_line(&mut self) {
        self.line.clear();
        self.widths.clear();
        self.row_starts.clear();
        self.row_starts.push(0);
        self.col = 0;
        self.rcol = 0;
        self.text_run.clear();
    }
}

/// 字符显示宽度(unicode-width 口径;`\t` 固定 1,见 put_char)。
fn char_width(c: char) -> usize {
    use unicode_width::UnicodeWidthChar;
    if c == '\t' {
        1
    } else {
        UnicodeWidthChar::width(c).unwrap_or(1)
    }
}

/// Consume one escape sequence starting at `data[0] == 0x1b`.
/// Returns its byte length, or None if the sequence is incomplete.
fn consume_escape(data: &[u8]) -> Option<usize> {
    if data.len() < 2 {
        return None;
    }
    match data[1] {
        b'[' => {
            // CSI: parameter/intermediate bytes 0x20–0x3F, final 0x40–0x7E
            let mut j = 2;
            while j < data.len() {
                let b = data[j];
                if (0x40..=0x7e).contains(&b) {
                    return Some(j + 1);
                }
                if b == 0x1b {
                    return Some(j); // new escape starts — end before it
                }
                if !(0x20..=0x3f).contains(&b) {
                    return Some(j + 1); // malformed: drop through it
                }
                j += 1;
            }
            None
        }
        b']' => {
            // OSC: … BEL or ESC \
            let mut j = 2;
            while j < data.len() {
                if data[j] == 0x07 {
                    return Some(j + 1);
                }
                if data[j] == 0x1b {
                    if j + 1 < data.len() {
                        return Some(j + 2); // ST (ESC \) — assume
                    }
                    return None;
                }
                j += 1;
            }
            None
        }
        _ => Some(2), // ESC + single byte (charset selects etc.)
    }
}

/// Scan cleaned-adjacent RAW bytes for `?1049h` / `?1049l` BEFORE
/// stripping. Runs on the same chunk the cleaner sees.
fn scan_alt_screen(chunk: &[u8], in_alt: bool) -> bool {
    // Windows over chunk boundaries: track with a tiny suffix matcher.
    // KISS: search for the full sequences; chunk-boundary split of the
    // 1049 sequence itself is handled by the caller keeping the last
    // 7 bytes and re-scanning (see TerminalHistoryEntry::feed).
    let enter = b"\x1b[?1049h";
    let leave = b"\x1b[?1049l";
    let mut alt = in_alt;
    let mut i = 0;
    while i < chunk.len() {
        if chunk[i..].starts_with(enter) {
            alt = true;
            i += enter.len();
        } else if chunk[i..].starts_with(leave) {
            alt = false;
            i += leave.len();
        } else {
            i += 1;
        }
    }
    alt
}

pub struct TerminalHistoryEntry {
    /// Cloned from `PtySession.alive` — flips false on dispatcher EOF,
    /// no extra wiring. Read by terminal_read's tab list.
    pub alive: Arc<AtomicBool>,
    buf: String,
    cleaner: AnsiCleaner,
    cwd: Option<String>,
    cwd_revision: u64,
    alt_screen: bool,
    /// Last few raw bytes, kept so a `?1049h/l` split across chunks is
    /// still detected (alt-screen scan windows over the boundary).
    scan_tail: Vec<u8>,
    /// True once total fed bytes exceeded the cap at least once.
    ever_truncated: bool,
    /// Current PTY winsize, mirrored via `set_size` (create + resize
    /// paths in src-tauri). Used to size the grid at creation.
    rows: u16,
    cols: u16,
    /// Live TUI grid。2026-08-17 修复:改为常驻(首个 chunk 起惰性
    /// 创建,逐 chunk 喂,退出 alt-screen 不销毁)——kimi-code /
    /// claude-code 都是 inline 渲染(从不发 ?1049h,实测 PTY 捕获
    /// 证实),alt-only 网格让 interaction watcher 对它们完全失明
    /// (生产日志三天 observed_tabs=0,零事件)。terminal_read 语义
    /// 不变:screen_snapshot 仍按 alt-screen 门控;watcher 走
    /// live_snapshot(不区分 alt/inline)。
    /// v2.1.10 review 修复(M-perf-3):网格独立成 Arc<parking_lot::
    /// Mutex> —— 全屏渲染(rows×cols → String,每 tab ~10KB 分配)
    /// 不再占用 history 全局锁(dispatcher 每 chunk feed 的热路径
    /// 锁),watcher 经 live_grid_handle 持 Arc 在锁外渲染,期间只挡
    /// 本 tab 自己的 feed。锁序不变量:store map → entry → grid,
    /// 任何路径不得持 grid 锁再取 entry / map 锁。
    grid: Option<Arc<parking_lot::Mutex<ScreenGrid>>>,
    /// 各会话上次「返回给模型」的 alt 快照文本指纹(DefaultHasher
    /// u64),按 conversation_id 分键。terminal_read 去重用:同一
    /// 画面反复全量重发烧 token 与每轮工具预算。必须按会话分键——
    /// 指纹若 tab 级共享,会话 A 读过后会话 B(同 tab)只会拿到
    /// 「画面一致」标记而永远看不到画面(复审修复 2026-08-17)。
    /// usize 是该会话已服务过的最大窗口(字节):窗口放大必须打破
    /// 去重,与 tail_fingerprints 同口径(2026-09-22 发版 review)。
    /// 仅内存态,随 tab 会话生命周期,无需持久化。
    snapshot_fingerprints: HashMap<String, (u64, usize)>,
    /// 非 alt 滚动历史路径的读取去重(2026-09-22,P0-3):按 conversation_id
    /// 分键,语义与 snapshot_fingerprints 一致;usize 是该会话已服务过的
    /// 最大窗口(字节)——窗口放大必须打破去重,否则 tail_kb 升级重读会
    /// 被错判「无新输出」(2026-09-22 发版 review 修复)。仅内存态。
    tail_fingerprints: HashMap<String, (u64, usize)>,
}

impl TerminalHistoryEntry {
    pub fn new(alive: Arc<AtomicBool>) -> Self {
        Self {
            alive,
            buf: String::new(),
            cleaner: AnsiCleaner::default(),
            cwd: None,
            cwd_revision: 0,
            alt_screen: false,
            scan_tail: Vec::new(),
            ever_truncated: false,
            rows: 24,
            cols: 80,
            grid: None,
            snapshot_fingerprints: HashMap::new(),
            tail_fingerprints: HashMap::new(),
        }
    }

    /// 喂一段 PTY 原始字节。返回 `Some` 表示 vt100 在本次(或此前
    /// snapshot 路径)panic 被 ScreenGrid 兜住 —— 调用方应落 app_log
    /// 取证;正常为 None。见 `screen.rs` 模块头的 2026-09-11 事故注释。
    pub fn feed(&mut self, chunk: &[u8]) -> Option<ScreenPanic> {
        // Alt-screen scan with 8-byte look-back so a split `?1049h/l`
        // is caught.
        let mut window = std::mem::take(&mut self.scan_tail);
        window.extend_from_slice(chunk);
        let new_alt = scan_alt_screen(&window, self.alt_screen);

        // 常驻网格:每个 chunk 都喂(inline TUI 与 alt-screen TUI 同链)。
        // vt100 自己处理 ?1049h/l 的主/备缓冲区切换与恢复,跨 chunk 的
        // 残段序列也由 vt100 内部缓冲,无需旧实现「进 alt 时从 enter
        // 序列起点重放」的补丁。网格锁是 per-tab 的(M-perf-3),这里
        // 的临界区只有 vt100 process 本身。panic 在 ScreenGrid 内部
        // 被隔离(2026-09-11):绝不外逸毒化 entry 锁或杀死
        // dispatcher 线程。
        let (rows, cols) = (self.rows, self.cols);
        let screen_panic = self
            .grid
            .get_or_insert_with(|| Arc::new(parking_lot::Mutex::new(ScreenGrid::new(rows, cols))))
            .lock()
            .feed(chunk);

        if new_alt {
            // P0 (2026-08-16): alt-screen 期间正文不进 buf;cleaner
            // 照常喂(保持其转义状态机同步),但行缓冲丢弃 —— TUI
            // 画面字节不属于 ring buffer,否则离开 alt 后第一个
            // 提交行会混入 TUI 残帧。
            let _ = self.cleaner.feed(chunk);
            self.cleaner.discard_line();
        } else {
            let text = self.cleaner.feed(chunk);
            self.buf.push_str(&text);
            if self.cleaner.line_truncated {
                self.ever_truncated = true;
            }
            if self.buf.len() > HISTORY_CAP_BYTES {
                self.ever_truncated = true;
                // Drop head up to the first newline past the overflow point
                // so we never start mid-line. `overflow` may land mid-
                // codepoint — slicing at it would panic, so find('\n')
                // from the next char boundary (the cut itself is always
                // just past a '\n', a valid boundary).
                let mut overflow = self.buf.len() - HISTORY_CAP_BYTES;
                while !self.buf.is_char_boundary(overflow) {
                    overflow += 1;
                }
                let cut = self.buf[overflow..]
                    .find('\n')
                    .map(|p| overflow + p + 1)
                    .unwrap_or_else(|| {
                        // 复审修复(2026-08-16):溢出区无换行 = 一条超长单行
                        // (如 cat 200KB 无换行的 minified JSON)。旧实现
                        // unwrap_or(buf.len()) 把【整个 buf】清空 —— 之前
                        // 完整的小行也一起丢,且分块到达时每块都触发一次全清,
                        // tail() 恒空 + truncated=true,LLM 对该输出完全不可见。
                        // 这里保留尾部 HISTORY_CAP_BYTES(对齐到字符边界,
                        // 避免 drain 踩到 UTF-8 中间)。
                        let mut cut = self.buf.len().saturating_sub(HISTORY_CAP_BYTES);
                        while !self.buf.is_char_boundary(cut) {
                            cut += 1;
                        }
                        cut
                    });
                self.buf.drain(..cut);
            }
        }

        self.alt_screen = new_alt;
        const KEEP: usize = 8; // > len("\x1b[?1049h") - 1
        if window.len() > KEEP {
            self.scan_tail = window[window.len() - KEEP..].to_vec();
        } else {
            self.scan_tail = window;
        }
        screen_panic
    }

    pub fn set_cwd(&mut self, cwd: String) {
        if self.cwd.as_ref() != Some(&cwd) {
            self.cwd = Some(cwd);
            self.cwd_revision = self.cwd_revision.saturating_add(1);
        }
    }

    pub fn cwd(&self) -> Option<&str> {
        self.cwd.as_deref()
    }

    pub fn cwd_revision(&self) -> u64 {
        self.cwd_revision
    }

    pub fn in_alt_screen(&self) -> bool {
        self.alt_screen
    }

    /// Mirror the PTY winsize; resizes the live grid when present.
    /// `Some` = vt100 panic 被兜住(见 `feed`),调用方落 app_log。
    pub fn set_size(&mut self, rows: u16, cols: u16) -> Option<ScreenPanic> {
        self.rows = rows;
        self.cols = cols;
        self.cleaner.set_cols(cols);
        self.grid
            .as_ref()
            .and_then(|g| g.lock().set_size(rows, cols))
    }

    /// watcher 专用 drain(2026-09-11 review):snapshot 路径没有返回位,
    /// panic 先挂在 ScreenGrid 的 pending 里 —— 静止 TUI 不再产出 stdout
    /// 时,feed/set_size 永远不会来取,由 watcher 每轮取走落 app_log。
    /// 与 feed/set_size 的 take 先到先得,不重复上报。
    pub fn drain_screen_panic(&mut self) -> Option<ScreenPanic> {
        self.grid
            .as_ref()
            .and_then(|g| g.lock().take_pending_panic())
    }

    /// Rendered TUI snapshot for terminal_read; Some only while in the
    /// alternate screen(网格虽常驻,但 terminal_read 的 inline tab
    /// 滚动历史路径语义不变 —— 2026-08-17 网格常驻化时显式保门控)。
    pub fn screen_snapshot(&self) -> Option<ScreenSnapshot> {
        if self.alt_screen {
            self.grid.as_ref().map(|g| g.lock().snapshot())
        } else {
            None
        }
    }

    /// interaction watcher 专用:不区分 alt-screen / inline TUI 的实时
    /// 画面。kimi-code、claude-code 均 inline 渲染(不发 ?1049h),
    /// alt-only 快照对它们恒为 None。普通 shell tab 也有画面,白名单
    /// 识别(driving_roster)会把它滤成 agent=None,watcher 不匹配。
    pub fn live_snapshot(&self) -> Option<ScreenSnapshot> {
        self.grid.as_ref().map(|g| g.lock().snapshot())
    }

    /// interaction watcher 的锁外渲染入口(v2.1.10 review 修复,
    /// M-perf-3):返回常驻网格的 Arc 共享句柄 —— 调用方在 entry /
    /// map 锁【外】自行 lock 渲染,渲染期间只挡本 tab 自己的 feed。
    /// 锁序:store map → entry → grid(与 feed / set_size /
    /// terminal_read 同向;watcher 先放 map/entry 锁再锁 grid,无
    /// 反向持锁路径)。
    pub fn live_grid_handle(&self) -> Option<Arc<parking_lot::Mutex<ScreenGrid>>> {
        self.grid.clone()
    }

    /// 快照 + 文本相对该会话上次「返回给模型」是否变化(指纹只覆盖
    /// 文本:光标/尺寸变化但文本一致也算未变,光标信息由调用方照常
    /// 带出)。按 conversation_id 分键:新会话首次读取必为 changed
    /// (它还没见过画面)。窗口语义与 `tail_read_changed` 一致:
    /// `max_bytes` 大于本会话已服务过的窗口时视为 changed(2026-09-22
    /// 发版 review 修复 —— 截断后 tail_kb 升级重读必须拿到完整画面)。
    /// alt 快照路径的去重入口;非 alt 滚动历史
    /// 路径的对应去重走 `tail_read_changed`(2026-09-22,P0-3)。
    pub fn screen_snapshot_changed(
        &mut self,
        conversation_id: &str,
        max_bytes: usize,
    ) -> Option<(ScreenSnapshot, bool)> {
        let snap = self.screen_snapshot()?;
        let fp = snapshot_fingerprint(&snap.text);
        let changed = match self.snapshot_fingerprints.get(conversation_id) {
            Some(&(prev_fp, served)) => prev_fp != fp || max_bytes > served,
            None => true,
        };
        // 防御性上限:长寿 tab × 大量会话时 map 会无界增长。超限即
        // 清空——代价仅是各会话下一次读取重新全量一次,正确性无损。
        if self.snapshot_fingerprints.len() >= 64
            && !self.snapshot_fingerprints.contains_key(conversation_id)
        {
            self.snapshot_fingerprints.clear();
        }
        // 指纹一致的命中(含更小窗口的去重命中)served 只上调不下调
        // —— 与 tail_read_changed 同口径(2026-09-22 发版 review R2)。
        let served_now = match self.snapshot_fingerprints.get(conversation_id) {
            Some(&(prev_fp, served)) if prev_fp == fp => served.max(max_bytes),
            _ => max_bytes,
        };
        self.snapshot_fingerprints
            .insert(conversation_id.to_string(), (fp, served_now));
        Some((snap, changed))
    }

    /// 非 alt 滚动历史路径的读取去重(2026-09-22,P0-3):buffer 快照指纹
    /// 与本会话上次读取一致时,terminal_read 只回一行「无新输出」提示,
    /// 斩断「读一次 → 没变 → 再读」的轮询 —— 那种轮询每次调用都是一次
    /// 完整 LLM round-trip。指纹在 tail_kb 切片**前**的完整 buffer 上
    /// 计算:buffer 变了 tail 必然变。窗口语义(2026-09-22 发版 review
    /// 修复):`max_bytes` 大于本会话已服务过的窗口时视为 changed ——
    /// tail_kb 升级重读必须拿到更早历史,否则模型在截断提示后永远翻不
    /// 回 buffer 前段;窗口不放大且指纹一致才命中去重。
    pub fn tail_read_changed(
        &mut self,
        conversation_id: &str,
        buf_text: &str,
        max_bytes: usize,
    ) -> bool {
        let fp = snapshot_fingerprint(buf_text);
        let changed = match self.tail_fingerprints.get(conversation_id) {
            Some(&(prev_fp, served)) => prev_fp != fp || max_bytes > served,
            None => true,
        };
        // 防御性上限同 snapshot_fingerprints:超限清空,代价仅是各会话
        // 下一次读取重新全量一次。
        if self.tail_fingerprints.len() >= 64
            && !self.tail_fingerprints.contains_key(conversation_id)
        {
            self.tail_fingerprints.clear();
        }
        // buffer 变化后已服务窗口随新指纹重置为本次请求的窗口;指纹
        // 一致的命中(含更小窗口的去重命中)只上调不下调 —— served 记
        // 的是本会话已服务过的**最大**窗口(2026-09-22 发版 review R2)。
        let served_now = match self.tail_fingerprints.get(conversation_id) {
            Some(&(prev_fp, served)) if prev_fp == fp => served.max(max_bytes),
            _ => max_bytes,
        };
        self.tail_fingerprints
            .insert(conversation_id.to_string(), (fp, served_now));
        changed
    }

    pub fn is_empty(&self) -> bool {
        // 未提交行(如 shell 提示符行)也算有内容 —— 行覆写模拟
        // 后它在 cleaner 里而不在 buf 里(2026-09-17)。
        self.buf.is_empty() && self.cleaner.line.is_empty()
    }

    /// Full cleaned buffer snapshot (owned), with the uncommitted
    /// current line appended. Used by terminal_read to copy out under
    /// one short lock, then slice/scrub lock-free.
    pub fn buf_snapshot(&self) -> String {
        let mut s = self.buf.clone();
        s.push_str(&self.cleaner.current_line());
        s
    }

    /// Last `max_bytes` of cleaned text (line-boundary aligned on the
    /// cut side), with the uncommitted current line appended. Second
    /// tuple element: true when more history existed than returned.
    /// 已知语义(v2.3.3 review R2-4):返回值可超出 max_bytes 至多一个
    /// 当前未提交行(行缓冲上限 LINE_CAP_CHARS,CJK 时 ~4B/char)——
    /// max_bytes 是 buf 侧预算,调用方(terminal_read)按软预算消费。
    pub fn tail(&self, max_bytes: usize) -> (String, bool) {
        let truncated = self.buf.len() > max_bytes || self.ever_truncated;
        let mut text = tail_text(&self.buf, max_bytes);
        text.push_str(&self.cleaner.current_line());
        (text, truncated)
    }
}

/// 快照文本指纹。DefaultHasher(SipHash-1-3)对已见输入无碰撞攻击
/// 面(快照来自本机 PTY,非恶意输入),u64 足够;不引入额外依赖。
fn snapshot_fingerprint(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// Line-boundary-aligned tail slice of `buf` (shared by
/// `TerminalHistoryEntry::tail` and the terminal_read tool's snapshot
/// path, which has no `ever_truncated` info and computes `truncated`
/// itself as `buf.len() > max_bytes`).
pub fn tail_text(buf: &str, max_bytes: usize) -> String {
    if buf.len() <= max_bytes {
        return buf.to_string();
    }
    let mut start = buf.len() - max_bytes;
    while !buf.is_char_boundary(start) {
        start += 1;
    }
    // Skip a leading partial line ONLY when it leaves a non-empty
    // remainder; otherwise keep from `start` (a full line exactly
    // max_bytes long must not align itself into an empty string).
    let cut = match buf[start..].find('\n') {
        Some(p) if start + p + 1 < buf.len() => start + p + 1,
        _ => start,
    };
    buf[cut..].to_string()
}

/// 整段终端原始文本 → 清洗后文本(2026-09-24,分层上下文 v2,
/// spec §3.6):与 TerminalHistoryEntry::feed 同一条 AnsiCleaner
/// 管线(\r 覆写 / ESC[K / \x08 / 宽度感知折行拼接),LLM 消费前的
/// 唯一清洗入口(agent_report 深读滚动日志用)。隐私不变量:scrub
/// 必须在其后调用 —— 不先还原行覆写,zsh 折行重绘会把连续 secret
/// 切成碎片绕过 scrub(E54)。
pub fn clean_terminal_text(raw: &str) -> String {
    // AnsiCleaner 的真实形态:feed 返回本次提交的整行文本,未提交
    // 的当前行挂在 cleaner 内部行缓冲上,经 current_line() 取出。
    let mut cleaner = AnsiCleaner::default();
    let mut out = cleaner.feed(raw.as_bytes());
    out.push_str(&cleaner.current_line());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    fn entry() -> TerminalHistoryEntry {
        TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)))
    }

    #[test]
    fn tail_read_changed_tracks_buffer_per_conversation() {
        let mut e = entry();
        e.feed(b"line1\n");
        let buf = e.buf_snapshot();
        assert!(
            e.tail_read_changed("conv-1", &buf, 8192),
            "first read must be changed"
        );
        assert!(
            !e.tail_read_changed("conv-1", &buf, 8192),
            "same buffer must dedup"
        );
        assert!(
            e.tail_read_changed("conv-2", &buf, 8192),
            "new conversation must see full content"
        );
        e.feed(b"line2\n");
        let buf2 = e.buf_snapshot();
        assert!(
            e.tail_read_changed("conv-1", &buf2, 8192),
            "new output must invalidate dedup"
        );
    }

    #[test]
    fn tail_read_changed_window_escalation_breaks_dedup() {
        // 2026-09-22 发版 review 修复:模型读 tail_kb=8 拿到截断提示后
        // 用 tail_kb=32 重读,buffer 未变也必须放行(更大窗口里有它
        // 没见过的更早历史);窗口不放大才命中去重。
        let mut e = entry();
        e.feed(b"line1\n");
        let buf = e.buf_snapshot();
        assert!(e.tail_read_changed("conv-1", &buf, 8 * 1024));
        assert!(
            e.tail_read_changed("conv-1", &buf, 32 * 1024),
            "larger window must break dedup"
        );
        assert!(
            !e.tail_read_changed("conv-1", &buf, 32 * 1024),
            "same window must dedup"
        );
        assert!(
            !e.tail_read_changed("conv-1", &buf, 8 * 1024),
            "smaller window within served range must dedup"
        );
        assert!(
            !e.tail_read_changed("conv-1", &buf, 32 * 1024),
            "served window must not shrink on a smaller-window dedup hit (R2)"
        );
        // buffer 变化后已服务窗口随新指纹重置:小窗读一次后,大窗
        // 重读仍放行。
        e.feed(b"line2\n");
        let buf2 = e.buf_snapshot();
        assert!(e.tail_read_changed("conv-1", &buf2, 1024));
        assert!(
            e.tail_read_changed("conv-1", &buf2, 32 * 1024),
            "window escalation after buffer change must break dedup"
        );
    }

    #[test]
    fn alt_screen_feeds_grid_snapshot_not_buffer() {
        let mut e = entry();
        e.feed(b"before\n");
        e.feed(b"\x1b[?1049h");
        e.feed(b"\x1b[1;1HTUI PANEL");
        // ring buffer 仍然停写(既有语义)
        let (out, _) = e.tail(4096);
        assert_eq!(out, "before\n");
        // 但网格快照可见画面
        let s = e.screen_snapshot().expect("snapshot while in alt screen");
        assert!(s.text.contains("TUI PANEL"), "{}", s.text);
        assert_eq!((s.rows, s.cols), (24, 80)); // 未 set_size 时的默认
        e.feed(b"\x1b[?1049l");
        // screen_snapshot 离开 alt 后不可用(alt 门控语义不变)——
        // 但常驻网格仍在,live_snapshot 继续可取(inline TUI 修复)。
        assert!(
            e.screen_snapshot().is_none(),
            "screen_snapshot gated off alt"
        );
        assert!(e.live_snapshot().is_some(), "grid retained after alt leave");
        e.feed(b"after\n");
        let (out, _) = e.tail(4096);
        assert_eq!(out, "before\nafter\n");
    }

    #[test]
    fn screen_snapshot_none_outside_alt_screen() {
        let mut e = entry();
        e.feed(b"plain\n");
        assert!(e.screen_snapshot().is_none());
    }

    #[test]
    fn live_grid_handle_shares_the_live_grid() {
        // v2.1.10 review 修复(M-perf-3):live_grid_handle 与 entry 共享
        // 同一网格 —— watcher 持句柄在 history 全局锁外渲染,看到的是
        // feed 持续更新的活画面(不是陈旧副本)。
        let mut e = entry();
        assert!(e.live_grid_handle().is_none(), "未喂过 chunk 无网格");
        e.feed(b"hello");
        let h = e.live_grid_handle().expect("handle after feed");
        assert_eq!(h.lock().snapshot().text, "hello");
        e.feed(b" world");
        assert_eq!(
            h.lock().snapshot().text,
            "hello world",
            "句柄必须共享同一网格,看到后续 feed"
        );
    }

    #[test]
    fn live_snapshot_available_outside_alt_screen() {
        // 2026-08-17 修复:kimi-code / claude-code 为 inline 渲染(从不
        // 发 ?1049h,实测 PTY 捕获证实)。terminal_read 的
        // screen_snapshot 仍按 alt 门控,但 watcher 的 live_snapshot
        // 必须能看到 inline 画面(此前 watcher 生产三天观测 0 tab)。
        let mut e = entry();
        e.feed(b"$ kimi\nWelcome to Kimi Code!\n");
        assert!(e.screen_snapshot().is_none(), "terminal_read 语义不变");
        let s = e.live_snapshot().expect("persistent grid snapshot");
        assert!(s.text.contains("Welcome to Kimi Code!"), "{}", s.text);
    }

    #[test]
    fn live_snapshot_tracks_inline_tui_redraw() {
        // kimi 风格 inline 重绘:擦行(\x1b[2K)+ 回车 + 光标上移,整帧
        // 原地重画,全程无 ?1049h。网格必须呈现当前帧(审批菜单)。
        let mut e = entry();
        e.feed(b"\x1b[2Kline one\r\n\x1b[2K> \r\n");
        e.feed(b"\x1b[2A\x1b[2KRun this command?\r\n\x1b[2K1. Approve once\r\n");
        let s = e.live_snapshot().unwrap();
        assert!(s.text.contains("Run this command?"), "{}", s.text);
        assert!(s.text.contains("1. Approve once"), "{}", s.text);
        assert!(
            !s.text.contains("line one"),
            "stale frame must be erased: {}",
            s.text
        );
    }

    #[test]
    fn live_snapshot_survives_alt_leave() {
        // 退出 alt-screen 后网格不销毁:vt100 恢复主缓冲区,watcher 仍
        // 能看到主屏;terminal_read 的 alt 快照路径照旧关闭。
        let mut e = entry();
        e.feed(b"shell-prompt$ ");
        e.feed(b"\x1b[?1049h");
        e.feed(b"\x1b[1;1HTUI PANEL");
        assert!(e.live_snapshot().unwrap().text.contains("TUI PANEL"));
        e.feed(b"\x1b[?1049l");
        assert!(
            e.screen_snapshot().is_none(),
            "terminal_read alt path closes"
        );
        let s = e.live_snapshot().expect("grid kept after leave");
        assert!(
            s.text.contains("shell-prompt$"),
            "main buffer restored: {}",
            s.text
        );
    }

    #[test]
    fn screen_snapshot_changed_flags_only_text_change() {
        // 指纹去重(terminal_read alt 路径):首次读取 changed=true;
        // 文本未变(含仅光标移动)→ false;文本变化 → 重新 true。
        let mut e = entry();
        e.feed(b"\x1b[?1049h");
        e.feed(b"\x1b[1;1HPANEL");
        let (_, changed) = e
            .screen_snapshot_changed("conv-1", 8192)
            .expect("in alt screen");
        assert!(changed, "first read must report changed");
        let (_, changed) = e.screen_snapshot_changed("conv-1", 8192).unwrap();
        assert!(!changed, "same text must report unchanged");
        // 仅光标移动:文本一致,仍算未变
        e.feed(b"\x1b[3;3H");
        let (snap, changed) = e.screen_snapshot_changed("conv-1", 8192).unwrap();
        assert!(!changed, "cursor-only move must report unchanged");
        assert_eq!((snap.cursor_row, snap.cursor_col), (2, 2));
        // 文本变化 → 重新视为 changed
        e.feed(b"\x1b[2;1Hmore");
        let (_, changed) = e.screen_snapshot_changed("conv-1", 8192).unwrap();
        assert!(changed, "text change must report changed");
    }

    #[test]
    fn screen_snapshot_changed_window_escalation_breaks_dedup() {
        // 2026-09-22 发版 review 修复:tail_kb 升级重读(更大窗口)
        // 必须打破 alt 快照去重,否则截断提示后画面顶部永远读不回。
        let mut e = entry();
        e.feed(b"\x1b[?1049h");
        e.feed(b"\x1b[1;1HPANEL");
        let (_, changed) = e.screen_snapshot_changed("conv-1", 1024).unwrap();
        assert!(changed, "first read must report changed");
        let (_, changed) = e.screen_snapshot_changed("conv-1", 8192).unwrap();
        assert!(changed, "larger window must break dedup");
        let (_, changed) = e.screen_snapshot_changed("conv-1", 8192).unwrap();
        assert!(!changed, "same window must dedup");
        let (_, changed) = e.screen_snapshot_changed("conv-1", 1024).unwrap();
        assert!(!changed, "smaller window within served range must dedup");
        let (_, changed) = e.screen_snapshot_changed("conv-1", 8192).unwrap();
        assert!(
            !changed,
            "served window must not shrink on a smaller-window dedup hit (R2)"
        );
    }

    #[test]
    fn screen_snapshot_changed_is_scoped_per_conversation() {
        // 复审修复(2026-08-17):指纹曾 tab 级共享 —— 会话 A 读过后,
        // 会话 B(同一 tab)首次读取也报 unchanged,永远看不到画面。
        // 按 conversation_id 分键后:新会话首次读取必 changed=true,
        // 同一会话重读仍去重,互不干扰。
        let mut e = entry();
        e.feed(b"\x1b[?1049h");
        e.feed(b"\x1b[1;1HPANEL");
        let (_, changed) = e.screen_snapshot_changed("conv-a", 8192).unwrap();
        assert!(changed, "conv-a first read must report changed");
        let (_, changed) = e.screen_snapshot_changed("conv-b", 8192).unwrap();
        assert!(
            changed,
            "conv-b first read must report changed (it never saw the screen)"
        );
        let (_, changed) = e.screen_snapshot_changed("conv-a", 8192).unwrap();
        assert!(!changed, "conv-a re-read must stay deduped");
        let (_, changed) = e.screen_snapshot_changed("conv-b", 8192).unwrap();
        assert!(!changed, "conv-b re-read must stay deduped");
    }

    #[test]
    fn split_enter_sequence_replays_from_sequence_start() {
        // `?1049h` 跨 chunk 切散:网格必须从 enter 序列起点重放,
        // 不能把序列残段 "49h" 当成画面文本。
        let mut e = entry();
        e.feed(b"\x1b[?10");
        e.feed(b"49htui");
        assert!(e.in_alt_screen());
        let s = e.screen_snapshot().unwrap();
        assert_eq!(
            s.text, "tui",
            "split enter prefix must not leak: {:?}",
            s.text
        );
    }

    #[test]
    fn set_size_before_enter_is_used_at_grid_creation() {
        let mut e = entry();
        e.set_size(50, 120);
        e.feed(b"\x1b[?1049h");
        e.feed(b"x");
        let s = e.screen_snapshot().unwrap();
        assert_eq!((s.rows, s.cols), (50, 120));
    }

    #[test]
    fn set_size_resizes_live_grid() {
        let mut e = entry();
        e.feed(b"\x1b[?1049h");
        e.set_size(10, 40);
        e.feed(b"x");
        let s = e.screen_snapshot().unwrap();
        assert_eq!((s.rows, s.cols), (10, 40));
    }

    #[test]
    fn strips_csi_and_osc_keeps_plain_text() {
        let mut e = entry();
        e.feed(b"\x1b[31mred\x1b[0m plain \x1b]0;title\x07text\n");
        let (out, truncated) = e.tail(4096);
        assert!(!truncated);
        assert_eq!(out, "red plain text\n");
    }

    #[test]
    fn escape_sequence_split_across_chunks_is_stripped() {
        let mut e = entry();
        e.feed(b"hello\x1b[3"); // CSI 残段
        e.feed(b"1mworld\x1b[0m"); // 补完 → 整段剥离
        let (out, _) = e.tail(4096);
        assert_eq!(out, "helloworld");
    }

    #[test]
    fn utf8_split_across_chunks_not_lossy() {
        let mut e = entry();
        let s = "中"; // 3 bytes E4 B8 AD
        let bytes = s.as_bytes();
        e.feed(&bytes[..1]);
        e.feed(&bytes[1..]);
        let (out, _) = e.tail(4096);
        assert_eq!(out, "中");
    }

    #[test]
    fn alt_screen_pauses_capture_and_resumes() {
        let mut e = entry();
        e.feed(b"before\n");
        e.feed(b"\x1b[?1049h"); // enter alt screen
        assert!(e.in_alt_screen());
        e.feed(b"tui garbage\r\n");
        e.feed(b"\x1b[?1049l"); // leave alt screen
        assert!(!e.in_alt_screen());
        e.feed(b"after\n");
        let (out, _) = e.tail(4096);
        assert_eq!(out, "before\nafter\n");
    }

    #[test]
    fn alt_screen_enter_split_across_chunks() {
        let mut e = entry();
        e.feed(b"\x1b[?10");
        e.feed(b"49htui");
        assert!(e.in_alt_screen());
        let (out, _) = e.tail(4096);
        assert_eq!(out, "");
        assert!(e.is_empty());
    }

    #[test]
    fn ring_buffer_keeps_only_tail_when_over_cap() {
        let mut e = entry();
        let line = "x".repeat(100) + "\n";
        // 喂入远超 64 KiB
        for _ in 0..(HISTORY_CAP_BYTES / 101 + 100) {
            e.feed(line.as_bytes());
        }
        let (out, truncated) = e.tail(usize::MAX);
        assert!(truncated, "over-cap feed must report truncated");
        assert!(out.len() <= HISTORY_CAP_BYTES);
        // 尾部完整行保留,头部按行边界丢弃(不出半行)
        assert!(out.ends_with(&line));
        assert!(!out.starts_with('x') || out.starts_with(&line));
    }

    #[test]
    fn tail_respects_max_bytes_and_reports_truncated() {
        let mut e = entry();
        e.feed(b"line1\nline2\nline3\n");
        let (out, truncated) = e.tail(6);
        assert!(truncated);
        assert_eq!(out, "line3\n");
    }

    #[test]
    fn carriage_return_overwrites_current_line() {
        // 行覆写模拟(2026-09-17,E54):\r 回当前屏幕行行首,后续
        // 字符覆写 —— 与真实终端一致(进度条式重绘只剩最终态)。
        // 旧行为(\r→\n)会把重绘碎片全部留下,正是回显行 secret
        // 被切碎绕过 scrub 的根因。
        let mut e = entry();
        e.feed(b"progress 50%\rprogress 100%\r\n");
        let (out, _) = e.tail(4096);
        assert_eq!(out, "progress 100%\n");
    }

    #[test]
    fn echo_line_wrap_redraw_does_not_fragment_credit_card() {
        // E54 回归。字节流取自真实 zsh PTY 捕获(36 列宽,
        // `zsh -f -i`,prompt "bogon% "):ZLE 对超出终端宽度的
        // 命令回显用「最后一列空格提交折行 + \r + ESC[K + 重写
        // 残段」——卡号 4111111111111111 被折行切成 row0 尾部
        // `4111111` 与 row1 `111111111`(中间夹折行空格与重写
        // 序列)。纯字节过滤(\r→\n)把它变成不连续碎片,credit
        // card 正则(13-19 位连续数字 + Luhn)无法命中,卡号以
        // 原文穿过 scrub 泄漏给 LLM。行覆写模拟必须把它拼回
        // 完整逻辑行,让 scrub 正常 redact。
        let mut e = entry();
        e.set_size(24, 36);
        e.feed(b"bogon% printf 'KAYATRACECARD=4111111 \r\x1b[K1\r111111111\\n'\r\nKAYATRACECARD=4111111111111111\r\n");
        let (out, _) = e.tail(4096);
        // 采集层必须还原出连续的完整卡号(否则 scrub 无从命中)。
        assert!(
            out.contains("KAYATRACECARD=4111111111111111"),
            "echo line must be reassembled, got: {out:?}"
        );
        let r = crate::llm::scrub::scrub_text(&out, crate::llm::scrub::ScrubLevel::Strict);
        assert!(
            !r.text.contains("4111111111111111"),
            "card leaked via echo redraw: {}",
            r.text
        );
        assert!(
            !r.text.contains("111111111"),
            "card fragment leaked via echo redraw: {}",
            r.text
        );
    }

    #[test]
    fn backspace_overwrites_previous_char() {
        // E54 附带症状回归:zsh bracketed-paste 回显首字符是
        // `p\x08printf`(先打 p、退格、再覆写 printf)。\x08
        // 必须退格一格,不能直接丢弃 —— 否则回显行变成
        // `pprintf`(命令名被污染)。
        let mut e = entry();
        e.feed(b"p\x08printf 'x=1'\r\n");
        let (out, _) = e.tail(4096);
        assert_eq!(out, "printf 'x=1'\n");
    }

    #[test]
    fn echo_line_wrap_redraw_cjk_does_not_corrupt_secret() {
        // v2.3.3 review R1 回归(CJK 宽度感知):旧字节模型把字节下标
        // 当显示列 —— 本例 10 列宽,「密码是」(3 CJK = 6 列)+ 10 位
        // 数字,真实折行点在 4 个数字后(第 7 char),旧模型按字节
        // 算出的「行首」落在第 1 个数字中间,`\r` + ESC[K + 重写残段
        // 后卡号被错位覆写成 `1567890890`(字节模型)而非
        // `1234567890`。字符 + 显示宽度模型必须还原连续 secret。
        let mut e = entry();
        e.set_size(24, 10);
        e.feed("密码是1234567890\r\x1b[K567890\n".as_bytes());
        let (out, _) = e.tail(4096);
        assert!(
            out.contains("密码是1234567890"),
            "CJK echo line must be reassembled by display column, got: {out:?}"
        );
    }

    #[test]
    fn backspace_at_screen_row_start_stays_put() {
        // v2.3.3 review R1:xterm 默认无 reverse-wraparound,屏幕行行首
        // 的 \x08 原地不动。旧字节模型无条件 col-1,折行行首会退进
        // 上一行污染其尾部。本例:5 列宽输入 abcdef(折行:abcde/f),
        // \r 回第二行行首(f 的位置),\x08 不得退回 e,随后 X 必须
        // 覆写 f → "abcdeX"(旧模型会给 "abcdXf")。
        let mut e = entry();
        e.set_size(24, 5);
        e.feed(b"abcdef\r\x08X\n");
        let (out, _) = e.tail(4096);
        assert_eq!(out, "abcdeX\n");
    }

    #[test]
    fn long_single_line_is_capped_and_reports_truncated() {
        // v2.3.3 review R1:行缓冲封顶(摊还式,旧实现每字节 drain
        // 64 KiB)。cat 无换行的超长单行:行缓冲封顶在
        // LINE_CAP_CHARS - SLACK,ever_truncated 置位,feed 保持
        // O(chunk) 摊还(不做墙钟断言,只验语义与上界)。
        let mut e = entry();
        let chunk = "x".repeat(HISTORY_CAP_BYTES);
        for _ in 0..4 {
            e.feed(chunk.as_bytes());
        }
        let (out, truncated) = e.tail(usize::MAX);
        assert!(truncated, "over-cap line must report truncated");
        assert!(
            out.len() <= LINE_CAP_CHARS,
            "line buffer must stay under the cap, got {} bytes",
            out.len()
        );
        assert!(out.ends_with('x'));
    }

    #[test]
    fn invalid_utf8_bytes_become_replacement_char() {
        // v2.3.3 review R1:text_run 解码路径 —— 非法字节序列各产一个
        // U+FFFD(宽 1),不吞掉其后合法内容,不 panic。
        let mut e = entry();
        e.feed(b"ab\xff\xfe cd\n");
        let (out, _) = e.tail(4096);
        assert_eq!(out, "ab\u{FFFD}\u{FFFD} cd\n");
    }

    #[test]
    fn tab_is_preserved_with_width_one() {
        // v2.3.3 review R2-1 回归:R1 重写丢失 \t 分派,tab 被当控制字节
        // 吞掉(TSV 等输出字符黏连)。锁:tab 保留、宽 1(不触发折行)。
        let mut e = entry();
        e.set_size(24, 10);
        e.feed(b"a\tb\n");
        let (out, _) = e.tail(4096);
        assert_eq!(out, "a\tb\n");
    }

    #[test]
    fn cwd_roundtrip() {
        let mut e = entry();
        assert_eq!(e.cwd(), None);
        e.set_cwd("/Users/x/proj".to_string());
        assert_eq!(e.cwd(), Some("/Users/x/proj"));
    }

    #[test]
    fn feed_reports_vt100_panic_and_stays_usable() {
        // 2026-09-11 事故:vt100 #28 panic 必须经 entry 上报(dispatcher
        // 据此落 app_log),且 entry 本身保持可用。
        let mut e = entry();
        assert!(e.feed("你".as_bytes()).is_none());
        assert!(e.set_size(2, 1).is_none());
        let panic = e
            .feed(b"\x1b[K")
            .expect("vt100 #28 panic must surface through entry");
        assert_eq!(panic.op, "feed");
        assert!(panic.message.contains("index out of bounds"));
        assert!(e.feed(b"ok").is_none());
        let s = e.live_snapshot().expect("grid usable after reset");
        assert!(!s.text.is_empty(), "{}", s.text);
    }

    #[test]
    fn store_insert_feed_remove_lifecycle() {
        let store = new_terminal_history_store();
        store.lock().unwrap().insert(
            "tab-1".to_string(),
            Arc::new(Mutex::new(TerminalHistoryEntry::new(Arc::new(
                AtomicBool::new(true),
            )))),
        );
        {
            // 与生产一致:map 锁只取句柄,feed 在 entry 锁内。
            let entry = get_history_entry(&store, "tab-1").unwrap();
            entry.lock().unwrap().feed(b"hello\n");
        }
        store.lock().unwrap().remove("tab-1");
        assert!(store.lock().unwrap().get("tab-1").is_none());
    }

    #[test]
    fn buf_snapshot_returns_full_buffer() {
        let mut e = entry();
        e.feed(b"line1\nline2\n");
        assert_eq!(e.buf_snapshot(), "line1\nline2\n");
        // Snapshot is owned — mutating the entry afterwards does not
        // affect the copy.
        e.feed(b"line3\n");
        let snap = e.buf_snapshot();
        assert_eq!(snap, "line1\nline2\nline3\n");
    }

    #[test]
    fn alive_flag_reflects_session_eof() {
        let alive = Arc::new(AtomicBool::new(true));
        let e = TerminalHistoryEntry::new(alive.clone());
        assert!(e.alive.load(Ordering::SeqCst));
        alive.store(false, Ordering::SeqCst);
        assert!(!e.alive.load(Ordering::SeqCst));
    }

    #[test]
    fn split_leave_sequence_ends_alt_snapshot_but_keeps_grid() {
        let mut e = entry();
        e.feed(b"\x1b[?1049h");
        e.feed(b"\x1b[1;1HPANEL");
        assert!(e.screen_snapshot().is_some());
        // `?1049l` 跨 chunk 切散:前半段到达时仍在 alt-screen,
        // 快照仍在;补全后 screen_snapshot 关闭,但网格常驻保留。
        e.feed(b"\x1b[?1049");
        assert!(e.in_alt_screen());
        assert!(e.screen_snapshot().is_some());
        e.feed(b"lafter\n");
        assert!(!e.in_alt_screen());
        assert!(e.screen_snapshot().is_none());
        // 常驻网格:inline TUI 修复的关键 —— 离开 alt 后网格不销毁,
        // live_snapshot 继续可取。语义:live_snapshot 返回**当前活动
        // 缓冲区**的网格,alt 里的 "PANEL" 随 vt100 主备切换回滚到
        // main("before" 之类);inline TUI(kimi/claude)从不进 alt,
        // 画面一直留在 main,所以 watcher 永远观测得到。
        assert!(e.live_snapshot().is_some());
        assert!(e.live_snapshot().is_some_and(|s| s.text.contains("after")));
        // leave 之后的正常文本恢复进 ring buffer
        let (out, _) = e.tail(4096);
        assert!(out.contains("after\n"), "{}", out);
    }

    #[test]
    fn clean_terminal_text_applies_line_overwrite_simulation() {
        // \r 覆写:最终文本只保留覆写结果(E54 碎片还原的消费面)。
        let cleaned = clean_terminal_text("hello SECRET\r\x1b[Kworld\n");
        assert!(cleaned.contains("world"));
        assert!(!cleaned.contains("SECRET"));
    }

    #[test]
    fn clean_terminal_text_preserves_uncommitted_trailing_line() {
        // 日志尾部常有不带 \n 的半行(未提交行),清洗后必须保留,
        // 否则 agent_report 读到的尾部会丢最后一截。
        assert_eq!(clean_terminal_text("partial"), "partial");
        assert_eq!(clean_terminal_text("line1\npartial"), "line1\npartial");
    }
}
