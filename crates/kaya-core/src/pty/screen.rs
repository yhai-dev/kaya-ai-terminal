// crates/kaya-core/src/pty/screen.rs
//
//! Alt-screen live screen grid for TUI snapshots.
//!
//! While a tab is in the alternate screen (`?1049h` … `?1049l`), the
//! ring buffer in `history.rs` stays paused; instead the raw chunks
//! feed this `vt100`-backed grid so `terminal_read` can return the
//! rendered screen text plus cursor position (spec
//! `docs/superpowers/specs/2026-08-16-chat-tui-orchestration-design.md` §4.1).
//!
//! Privacy: same contract as the history buffer — in-memory only,
//! never leaves the process, never written to disk; consumers must
//! scrub before the text reaches the LLM.
//!
//! 2026-09-11(vt100 panic containment):实测用户事故根因 ——
//! doy/vt100-rust#28(0.16.2 未修):`Row::resize` 收缩时若在最后一列
//! 截断宽字符,会留下悬空 wide cell;之后任何 `CSI K`(`ESC[K`,TUI 每
//! 帧重绘都发)触发 `Row::clear_wide` 越界 panic。kaya 的 dispatcher
//! 线程持 history store 全局锁喂本网格 —— 该 panic 会毒化锁并杀死
//! dispatcher(pane 停止收输出 → 假死/空白;terminal_read / watcher
//! 报 `poisoned lock`)。ScreenGrid 在 vt100 调用边界做 catch_unwind:
//! 吞掉 panic、重置 parser(旧状态不可信;不重置会让同一悬空 cell 在
//! 每个 CSI K 上反复 panic),把 `ScreenPanic` 交给调用方落 app_log;
//! 重置时保留 alt-screen 模式(重放 `?1049h`,否则与 entry 层的
//! `alt_screen` 标记不一致);snapshot 路径没有返回位,panic 挂在
//! pending 里由 watcher 每轮 `drain_screen_panic` 取走落日志。
//! 前端渲染路径不受影响(emit 在 feed 之前)。
//! panic payload 白名单审计只对 vt100 0.16.2 成立 —— 升级依赖时重新
//! 核对(0.16.2 的 panic 点只有越界/类型转换/UTF-8 文案,不含终端内容)。
//!
//! 2026-09-17(E19 修复):resize 代际计数(resize_generation)。窗口
//! 拖动 / AgentsSidebar 开合触发 resize_shell → set_size,vt100 重排
//! 换行 + TUI 收 SIGWINCH 重绘,画面尾部文本随之变化;interaction
//! watcher 此前只 hash 尾部文本,把重排当「画面动了 = 对方开工」误发
//! Busy、静止阈值后又误发 Idle,每个迁移经前端各起一次 host 回合
//! (2026-09-22 P0-1 起 Busy 不再起回合、只记事实;Idle 仍起)。
//! ScreenGrid 在每次尺寸实际变化的 set_size 时单调递增代际,watcher
//! 在同一把 grid 锁内随快照一并读出,据此把 resize 轮按静止处理。

/// One rendered-screen snapshot: plain text (rows joined by `\n`,
/// trailing blank lines trimmed), 0-based cursor, grid size.
pub struct ScreenSnapshot {
    pub text: String,
    pub cursor_row: u16,
    pub cursor_col: u16,
    pub rows: u16,
    pub cols: u16,
}

impl ScreenSnapshot {
    /// 原观察帧的进程内指纹；只传hash，不持久化或发送原始画面。
    pub fn observation_fingerprint(&self, resize_generation: u64) -> String {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        hash.update(b"kaya_observation_frame_v1");
        hash.update((self.text.len() as u64).to_be_bytes());
        hash.update(self.text.as_bytes());
        for value in [self.cursor_row, self.cursor_col, self.rows, self.cols] {
            hash.update(value.to_be_bytes());
        }
        hash.update(resize_generation.to_be_bytes());
        format!("{:x}", hash.finalize())
    }
}

/// 样式帧的正文:**逐屏幕行**取,行号与屏幕行号一一对应。
///
/// **不能用 `Screen::contents()`**:vt100 会把**折行**的行与下一行接成
/// 同一行正文(正文行数因此变少),而样式区间是按**屏幕行**编号的 ——
/// 两者一旦错位,「按样式所在行读正文」就会读到**别的屏幕行**的内容
/// (OpenCode 的模型行可能被读成相邻模型,Enter 就会落到错的行上)。
///
/// `Screen::rows(0, cols)` 逐行给正文、**不合并折行**,正好是屏幕行的
/// 投影。尾部空行照旧裁掉(与 `snapshot()` 同口径)。
fn styled_screen_text(screen: &vt100::Screen, rows: u16, cols: u16) -> String {
    let mut lines: Vec<String> = Vec::with_capacity(usize::from(rows));
    for line in screen.rows(0, cols).take(usize::from(rows)) {
        lines.push(line);
    }
    lines.join("\n").trim_end_matches('\n').to_owned()
}

/// 被 catch_unwind 吞下的 vt100 panic 摘要。`op` 是触发的操作
/// (`"feed"` / `"set_size"` / `"snapshot"`),`message` 是 panic payload
/// 文本(只含 vt100 的内部断言/越界信息,不含终端内容 —— 满足 app_log
/// payload 契约),`rows`/`cols` 是当时网格尺寸。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenPanic {
    pub op: &'static str,
    pub message: String,
    pub rows: u16,
    pub cols: u16,
}

/// 单元格的**背景色**(只来自 vt100 的 `Color`,不做任何归一化)。
///
/// 只保留背景 —— 焦点证据只需要背景(前景色会被主题 / 粗体干扰,不能
/// 唯一标识焦点行)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenBackground {
    /// 终端默认背景(没有显式背景色)。
    Default,
    /// 256 色索引。
    Indexed(u8),
    /// 真彩色。
    Rgb(u8, u8, u8),
}

impl ScreenBackground {
    fn from_vt100(color: vt100::Color) -> Self {
        match color {
            vt100::Color::Default => ScreenBackground::Default,
            vt100::Color::Idx(index) => ScreenBackground::Indexed(index),
            vt100::Color::Rgb(r, g, b) => ScreenBackground::Rgb(r, g, b),
        }
    }
}

/// 一段**连续同背景**的单元格区间(列号按**终端格**:宽字符占两格,
/// `end_col` 是开区间上界)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenStyleSpan {
    /// 屏幕行号(0 起)。
    pub row: u16,
    /// 起始列(含)。
    pub start_col: u16,
    /// 结束列(不含)。
    pub end_col: u16,
    /// 这一段的背景色。
    pub background: ScreenBackground,
}

/// **同一帧**里的正文 + 样式 + resize 代际。
///
/// 正文与样式必须来自**同一次采样**(同一把网格锁、同一帧)—— 拼装出来
/// 的「正文 + 样式」会指向不同的渲染时刻,焦点证据就成了假证据。
///
/// 正文**不折叠空行**:行号与屏幕行号一一对应,适配器才能按「样式所在
/// 行」读那一行的正文。
///
/// 隐私:纯内存,只存在进程内;不进 IPC、日志、审计与持久化。
#[derive(Clone, PartialEq, Eq)]
pub struct StyledRuntimeScreen {
    /// 屏幕正文(行号与屏幕行号一一对应)。
    pub text: String,
    /// 采样时的 resize 代际(同一次采样读出)。
    pub resize_generation: u64,
    /// 逐行的背景区间。
    pub spans: Vec<ScreenStyleSpan>,
}

impl StyledRuntimeScreen {
    /// 按终端列取同帧行内文本；不把边界截断的宽字符算进控件。
    pub fn text_in_columns(&self, row: u16, start: u16, end: u16) -> String {
        use unicode_width::UnicodeWidthChar;
        let mut col = 0usize;
        let mut base_included = false;
        self.text
            .split('\n')
            .nth(usize::from(row))
            .unwrap_or_default()
            .chars()
            .filter(|ch| {
                let width = UnicodeWidthChar::width(*ch).unwrap_or(0);
                if width == 0 {
                    return base_included;
                }
                let from = col;
                col += width;
                base_included = from >= usize::from(start) && col <= usize::from(end);
                base_included
            })
            .collect()
    }
}

/// **不打印正文**的 Debug(2026-11-06,Task 8)。
///
/// 派生 `Debug` 会把 `text`(**屏幕正文**)整段写进任何 `{:?}` / `{:#?}`
/// 输出 —— 正文可能含用户输入、密钥或第三方内容,而样式帧的正文从不被
/// 允许离开进程(不进 IPC / 日志 / 审计 / 持久化)。派生 Debug 会让
/// 「随手打个调试」变成正文外泄路径。
///
/// 这里只打印**结构元数据**:resize 代际、正文**长度**与样式区间
/// (区间只有行号 / 列号 / 背景色,不含任何字符)。
impl std::fmt::Debug for StyledRuntimeScreen {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StyledRuntimeScreen")
            .field("text_len", &self.text.len())
            .field("resize_generation", &self.resize_generation)
            .field("spans", &self.spans)
            .finish()
    }
}

pub struct ScreenGrid {
    parser: vt100::Parser,
    /// 当前尺寸(缓存一份:panic 后重建 parser 用,且 snapshot 空返回
    /// 时无需再从不可信的 parser 读)。
    rows: u16,
    cols: u16,
    /// 最近一次被吞掉的 panic(先到先得:`feed`/`set_size` 的 take、
    /// watcher 的 `take_pending_panic` 哪个先来哪个取走)。未取走前
    /// 再次 panic 时**后者覆盖前者**(丢的是更早一条日志,不是状态;
    /// 拒绝双报比保全每一条更重要)。
    last_panic: Option<ScreenPanic>,
    /// resize 代际(2026-09-17,E19):每次尺寸实际变化的 set_size
    /// 单调递增一次;interaction watcher 据此区分「resize 重排/重绘
    /// 导致的 tail 变化」与「真实内容变化」。同尺寸调用不递增
    /// (vt100 同尺寸 set_size 不重排,TUI 也不收 SIGWINCH,tail 不会
    /// 变);parser 被 record_panic 重建时代际保留(它是网格生命周期
    /// 的属性,不是 parser 内部状态)。
    resize_generation: u64,
}

impl ScreenGrid {
    /// `rows`/`cols` clamped to ≥1: vt100 panics on a zero dimension.
    pub fn new(rows: u16, cols: u16) -> Self {
        let (rows, cols) = (rows.max(1), cols.max(1));
        Self {
            parser: vt100::Parser::new(rows, cols, 0),
            rows,
            cols,
            last_panic: None,
            resize_generation: 0,
        }
    }

    /// 喂一段 PTY 原始字节。vt100 panic 被隔离并返回(已重置 parser);
    /// 正常返回 None。
    pub fn feed(&mut self, chunk: &[u8]) -> Option<ScreenPanic> {
        if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.parser.process(chunk);
        })) {
            self.record_panic("feed", payload);
        }
        self.last_panic.take()
    }

    pub fn set_size(&mut self, rows: u16, cols: u16) -> Option<ScreenPanic> {
        let (rows, cols) = (rows.max(1), cols.max(1));
        // E19(2026-09-17):只在尺寸实际变化时递增代际 —— 前端 fit 可能
        // 以相同尺寸反复触发 resize_shell,同尺寸 vt100 不重排、tail
        // 不变,递增只会徒增 watcher 的 resize 轮判定噪音。
        if (rows, cols) != (self.rows, self.cols) {
            self.resize_generation = self.resize_generation.wrapping_add(1);
        }
        self.rows = rows;
        self.cols = cols;
        if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.parser.screen_mut().set_size(rows, cols);
        })) {
            self.record_panic("set_size", payload);
        }
        self.last_panic.take()
    }

    /// resize 代际(2026-09-17,E19):interaction watcher 在每轮观察里
    /// 与快照同锁读出,识别「本轮 tail 变化是否伴随 resize」。只读。
    pub fn resize_generation(&self) -> u64 {
        self.resize_generation
    }

    pub fn snapshot(&mut self) -> ScreenSnapshot {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.render_snapshot())) {
            Ok(snapshot) => snapshot,
            Err(payload) => {
                self.record_panic("snapshot", payload);
                // 网格已重置:返回空画面(下一次 feed/set_size,或 watcher
                // 的 drain_screen_panic 上报 panic)。
                ScreenSnapshot {
                    text: String::new(),
                    cursor_row: 0,
                    cursor_col: 0,
                    rows: self.rows,
                    cols: self.cols,
                }
            }
        }
    }

    /// 派发输入证明用的逐行原帧：**逐屏幕行**取正文(`rows(0, cols)`),
    /// 不合并折行、不折叠空行 —— 保证 `cursor_row` 与该行正文一一对应。
    ///
    /// 不能用 `contents()`:它会把软折行的行与下一行接成同一行,而
    /// `cursor_row` 仍是屏幕行号;两者错位后输入区 / 布局闸会读到别的
    /// 屏幕行(可能把未知画面误判成 Empty)。仅在请求内存比较,不用于
    /// LLM / 持久化出口。
    pub fn input_snapshot(&mut self) -> ScreenSnapshot {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let screen = self.parser.screen();
            let (rows, cols) = screen.size();
            let (cursor_row, cursor_col) = screen.cursor_position();
            ScreenSnapshot {
                text: styled_screen_text(screen, rows, cols),
                cursor_row,
                cursor_col,
                rows,
                cols,
            }
        })) {
            Ok(snapshot) => snapshot,
            Err(payload) => {
                self.record_panic("snapshot", payload);
                ScreenSnapshot {
                    text: String::new(),
                    cursor_row: 0,
                    cursor_col: 0,
                    rows: self.rows,
                    cols: self.cols,
                }
            }
        }
    }

    /// **样式帧**快照:正文 + 逐格背景 + resize 代际(同一次采样)。
    ///
    /// 焦点证据的唯一来源:OpenCode 的 `/models` 对话框把行焦点渲染成
    /// **背景色**,纯文本画面里看不到焦点在哪一行 —— 没有样式帧就没法
    /// 证明 Enter 会落在哪一行(fail closed)。
    ///
    /// 与 [`ScreenGrid::snapshot`] 同一个 panic 隔离边界:vt100 崩了就
    /// 返回空帧并上报,绝不把半个网格交出去。
    ///
    /// 正文**不折叠空行**(行号 == 屏幕行号),样式区间按**终端格**计
    /// (宽字符占两格)。
    pub fn styled_snapshot(&mut self) -> StyledRuntimeScreen {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.render_styled_snapshot()
        })) {
            Ok(snapshot) => snapshot,
            Err(payload) => {
                self.record_panic("styled_snapshot", payload);
                StyledRuntimeScreen {
                    text: String::new(),
                    resize_generation: self.resize_generation,
                    spans: Vec::new(),
                }
            }
        }
    }

    /// 取出「还没被 feed/set_size 带出」的 panic(snapshot 路径产生的,
    /// 或记录后被下一次快照读取前一直挂着的)。watcher 每轮 drain 一次,
    /// 保证不产出 stdout 的静止 tab 的 snapshot panic 也能落日志。
    pub fn take_pending_panic(&mut self) -> Option<ScreenPanic> {
        self.last_panic.take()
    }

    fn render_snapshot(&self) -> ScreenSnapshot {
        let screen = self.parser.screen();
        let (rows, cols) = screen.size();
        let (cursor_row, cursor_col) = screen.cursor_position();
        // trim_end_matches('\n'): grid::write_contents already skips
        // trailing empty cells and strips trailing newlines, so only
        // blank rows remain to trim — pure token waste for the LLM.
        // A trailing space the app actually wrote (e.g. a prompt's
        // "> ") must survive; a blanket trim_end would eat it. Cursor
        // position is reported separately, so trimming cannot hide
        // where input goes.
        let text = screen.contents().trim_end_matches('\n').to_string();
        let text = collapse_blank_runs(&text);
        ScreenSnapshot {
            text,
            cursor_row,
            cursor_col,
            rows,
            cols,
        }
    }

    /// **结构化观察帧**快照:逐行正文 + 光标 + 尺寸 + 背景样式 + resize
    /// 代际,全部出自**同一次 `self.parser.screen()` borrow、同一次渲染
    /// pass**(2026-11-23,Task 1)。watcher 的一轮观察需要一份帧内同时
    /// 拿到这些字段 —— 由 `snapshot()` 与 `styled_snapshot()` 两次独立
    /// 渲染拼出来的「正文 + 样式」指向不同的渲染时刻,焦点证据就成了
    /// 假证据。
    ///
    /// 正文**不折叠空行**(行号 == 屏幕行号),legacy 折叠只发生在
    /// `ScreenFrame::tail()`。`captured_at` 由调用方在持 grid 锁时取。
    ///
    /// 与 [`ScreenGrid::snapshot`] 同一个 panic 隔离边界:vt100 崩了就
    /// 返回空帧(无样式、零光标、保留尺寸与代际)并上报,绝不复用旧帧。
    pub fn observation_frame(
        &mut self,
        captured_at: std::time::Instant,
    ) -> super::screen_frame::ScreenFrame {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.render_observation_frame(captured_at)
        })) {
            Ok(frame) => frame,
            Err(payload) => {
                self.record_panic("observation_frame", payload);
                super::screen_frame::ScreenFrame::empty(
                    self.rows,
                    self.cols,
                    self.resize_generation,
                    captured_at,
                )
            }
        }
    }

    /// 观察帧渲染:同一次 `screen()` borrow 内读逐行正文、contents 口径
    /// 折行正文、光标、尺寸和背景 spans,再算帧指纹。样式区间复用
    /// [`ScreenGrid::collect_background_spans`](与 `render_styled_snapshot`
    /// 同一份合并逻辑,不是第二份实现)。
    fn render_observation_frame(
        &self,
        captured_at: std::time::Instant,
    ) -> super::screen_frame::ScreenFrame {
        let screen = self.parser.screen();
        let (rows, cols) = screen.size();
        let (cursor_row, cursor_col) = screen.cursor_position();
        let text = styled_screen_text(&screen, rows, cols);
        // contents() 口径(折行并入下一行)与逐行正文**同一次 borrow** 读出
        // —— Task 2:tail()/观察指纹消费这份旧 snapshot 语义,行/样式坐标
        // 仍用逐行正文。一次渲染,两种视图,绝不拼两次渲染。
        let wrapped_text = screen.contents().trim_end_matches('\n').to_owned();
        let spans = self.collect_background_spans(&screen, rows, cols);
        // 指纹复用 ScreenSnapshot 的同域哈希(帧身份 = contents 口径正文 +
        // 光标 + 尺寸 + resize 代际,与 tail 消费方同口径)。
        let frame_fingerprint = ScreenSnapshot {
            text: wrapped_text.clone(),
            cursor_row,
            cursor_col,
            rows,
            cols,
        }
        .observation_fingerprint(self.resize_generation);
        super::screen_frame::ScreenFrame {
            text,
            wrapped_text,
            cursor: super::screen_frame::ScreenCursor {
                row: cursor_row,
                col: cursor_col,
            },
            #[cfg(feature = "isolated-test")]
            cursor_hidden: Some(screen.hide_cursor()),
            rows,
            cols,
            resize_generation: self.resize_generation,
            captured_at,
            frame_fingerprint,
            styles: Some(spans),
        }
    }

    /// 逐格收集**连续同背景**的单元格区间(列号按**终端格**:宽字符占
    /// 两格,`end_col` 是开区间上界)。`render_styled_snapshot` 与
    /// `render_observation_frame` 共用的唯一实现。
    fn collect_background_spans(
        &self,
        screen: &vt100::Screen,
        rows: u16,
        cols: u16,
    ) -> Vec<ScreenStyleSpan> {
        let mut spans: Vec<ScreenStyleSpan> = Vec::new();
        for row in 0..rows {
            let mut start_col: u16 = 0;
            let mut current: Option<ScreenBackground> = None;
            for col in 0..cols {
                let background = self.cell_background(screen, row, col);
                match current {
                    Some(previous) if previous == background => {}
                    Some(previous) => {
                        spans.push(ScreenStyleSpan {
                            row,
                            start_col,
                            end_col: col,
                            background: previous,
                        });
                        start_col = col;
                        current = Some(background);
                    }
                    None => current = Some(background),
                }
            }
            if let Some(background) = current {
                spans.push(ScreenStyleSpan {
                    row,
                    start_col,
                    end_col: cols,
                    background,
                });
            }
        }
        spans
    }

    /// 样式帧渲染(与 [`ScreenGrid::render_snapshot`] 同一个采样)。
    ///
    /// 逐格读 vt100 的背景色,把**同行、同背景、列区间连续**的格子并成
    /// 一个区间(合并逻辑在 [`ScreenGrid::collect_background_spans`])。
    /// 列号按**终端格**计:宽字符占两格(第二个格子是它的
    /// continuation),所以区间上界可能落在宽字符中间 —— 这正是终端的
    /// 真实列语义。
    ///
    /// 正文用**不折叠空行**的版本:行号与屏幕行号一一对应,适配器才能
    /// 按「样式所在行」读那一行正文。
    fn render_styled_snapshot(&self) -> StyledRuntimeScreen {
        let screen = self.parser.screen();
        let (rows, cols) = screen.size();
        let spans = self.collect_background_spans(&screen, rows, cols);
        StyledRuntimeScreen {
            text: styled_screen_text(&screen, rows, cols),
            resize_generation: self.resize_generation,
            spans,
        }
    }

    /// 一个格子的背景色。
    ///
    /// 宽字符的**第二个格子**(continuation)在 vt100 里不是独立单元格 ——
    /// `Screen::cell` 对它返回 `None`。它必须继承前一个格子的背景,
    /// 否则宽字符那一行的背景区间会在字符中间断开(列区间就不再是
    /// 终端格语义)。
    fn cell_background(&self, screen: &vt100::Screen, row: u16, col: u16) -> ScreenBackground {
        if let Some(cell) = screen.cell(row, col) {
            if cell.is_wide_continuation() {
                // 宽字符的第二个格子:继承前一个格子的背景(它本身没有内容)。
                if col > 0 {
                    if let Some(previous) = screen.cell(row, col - 1) {
                        return ScreenBackground::from_vt100(previous.bgcolor());
                    }
                }
                return ScreenBackground::Default;
            }
            return ScreenBackground::from_vt100(cell.bgcolor());
        }
        ScreenBackground::Default
    }

    /// 记录被吞的 panic 并重建 parser。重建而非保留:panic 可能发生在
    /// 半途,旧状态不可信;且悬空 wide cell 不清理会让每个 `CSI K`
    /// 都再 panic 一次。重建前若处于 alt-screen,重置后重放
    /// `?1049h` —— 否则网格回到主缓冲区而 kaya 自己的 `alt_screen`
    /// 标记仍为 true,terminal_read 的 alt 门控会对着主缓冲区空画面
    /// 取快照(内容同样丢失,TUI 下次整屏重绘恢复)。
    fn record_panic(&mut self, op: &'static str, payload: Box<dyn std::any::Any + Send>) {
        let message = if let Some(s) = payload.downcast_ref::<&'static str>() {
            (*s).to_string()
        } else if let Some(s) = payload.downcast_ref::<String>() {
            s.clone()
        } else {
            "unknown vt100 panic payload".to_string()
        };
        let was_alt = self.parser.screen().alternate_screen();
        self.parser = vt100::Parser::new(self.rows, self.cols, 0);
        if was_alt {
            // 重建后的重放也必须在 containment 边界内:调用方可能正持
            // history store 锁(dispatcher / resize_shell / watcher),
            // 这里若 panic 会把事故原样带回来。重放失败只降级为主缓冲
            // 区,原始 panic 照常上报。
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.parser.process(b"\x1b[?1049h");
            }));
        }
        self.last_panic = Some(ScreenPanic {
            op,
            message,
            rows: self.rows,
            cols: self.cols,
        });
    }

    /// 测试用:当前是否处于备用屏幕(vt100 内部状态,`record_panic`
    /// 重建后必须与 `TerminalHistoryEntry::alt_screen` 保持一致)。
    #[cfg(test)]
    fn alternate_screen(&self) -> bool {
        self.parser.screen().alternate_screen()
    }
}

/// 把 3 个及以上连续空行折叠为 1 个;2 个及以下原样保留(双空行
/// 常是 TUI 有意的段落间距,折叠会破坏布局观感;3+ 多半是噪声,
/// 原样进 LLM 上下文纯烧 token)。行尾空白 vt100 渲染时已剥离,
/// 故「空行」按 `line.is_empty()` 判定即可。
///
/// `pub(crate)`:legacy 空行折叠只允许发生在 `ScreenFrame::tail()`
/// (旧 `screen_tail` 出口兼容);帧内行 / 样式坐标永远不折叠。
pub(crate) fn collapse_blank_runs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blanks = 0usize; // 待写出的连续空行数
    let mut first = true;
    let flush_blanks = |out: &mut String, blanks: usize, first: &mut bool| {
        let keep = if blanks >= 3 { 1 } else { blanks };
        for _ in 0..keep {
            if !*first {
                out.push('\n');
            }
            *first = false;
        }
    };
    for line in text.split('\n') {
        if line.is_empty() {
            blanks += 1;
            continue;
        }
        flush_blanks(&mut out, blanks, &mut first);
        blanks = 0;
        if !first {
            out.push('\n');
        }
        out.push_str(line);
        first = false;
    }
    // snapshot 上游已 trim 尾部空行,这里 blanks 通常为 0;防御性收尾。
    flush_blanks(&mut out, blanks, &mut first);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn styled_snapshot_keeps_wrapped_rows_inside_the_picker_area_apart() {
        // 弹层里一个**折行**的模型行(占两行) + 上方一行 + 下面的焦点行:
        // 每一行的正文都必须留在**自己那一行** —— 折行一旦被合并,「按样式
        // 所在行读正文」就会读到**别的屏幕行**(模型名被读成相邻模型)。
        let mut grid = ScreenGrid::new(6, 12);
        grid.feed(b"\x1b[1;1HTOPLINE");
        // 13 列正文在 12 列宽的网格里折行 → 屏幕行 1 + 2。
        grid.feed(b"\x1b[2;1H\x1b[43mLONGMODELNAME");
        grid.feed(b"\x1b[4;1H\x1b[42mFOCUS\x1b[0m");
        let styled = grid.styled_snapshot();
        let lines: Vec<&str> = styled.text.split('\n').collect();
        assert_eq!(lines[0], "TOPLINE");
        assert_eq!(
            lines[1], "LONGMODELNAM",
            "the wrapped row keeps its own line"
        );
        assert_eq!(lines[2], "E", "the continuation is its own line");
        assert_eq!(lines[3], "FOCUS");
        // 焦点行的样式行号与正文行号一一对应。
        let focus = styled
            .spans
            .iter()
            .find(|span| span.background == ScreenBackground::Indexed(2))
            .expect("focused background");
        assert_eq!(focus.row, 3);
        assert_eq!(lines[usize::from(focus.row)], "FOCUS");
        // 折行模型行的样式也落在它**自己的**那一行。
        let model = styled
            .spans
            .iter()
            .find(|span| span.background == ScreenBackground::Indexed(3))
            .expect("model row background");
        assert_eq!(model.row, 1);
        assert_eq!(lines[usize::from(model.row)], "LONGMODELNAM");
    }

    #[test]
    fn styled_snapshot_keeps_wrapped_rows_as_separate_lines() {
        // 折行的行**不能**与下一行合并成一行正文:vt100 的 `contents()`
        // 会把折行接上下一行(正文行数变少),而样式区间是按**屏幕行**
        // 编号的 —— 两者一旦错位,「按样式所在行读正文」就会读到**别的
        // 屏幕行**的内容(OpenCode 的模型行可能被读成相邻模型)。
        let mut grid = ScreenGrid::new(4, 10);
        // 16 列正文在 10 列宽的网格里折行 → 屏幕上是**两行**。
        grid.feed(b"\x1b[1;1HABCDEFGHIJKLMNOP");
        // 第三行带背景色(模拟弹层里的焦点行)。
        grid.feed(b"\x1b[3;1H\x1b[42mFOCUS\x1b[0m");
        let styled = grid.styled_snapshot();
        let lines: Vec<&str> = styled.text.split('\n').collect();
        assert_eq!(lines[0], "ABCDEFGHIJ", "wrapped row must stay its own line");
        assert_eq!(lines[1], "KLMNOP", "the continuation row is its own line");
        assert_eq!(lines[2], "FOCUS");
        // 样式行号与正文行号**一一对应**。
        let span = styled
            .spans
            .iter()
            .find(|span| span.background == ScreenBackground::Indexed(2))
            .expect("focused background");
        assert_eq!(span.row, 2);
        assert_eq!(
            lines[usize::from(span.row)],
            "FOCUS",
            "the styled row must read back its own screen row"
        );
    }

    #[test]
    fn styled_snapshot_reports_the_focused_background_span() {
        // 焦点行用背景色渲染(OpenCode 的 `/models` 对话框):纯文本画面里
        // 看不到焦点,只有样式帧能证明 Enter 会落在哪一行。
        let mut grid = ScreenGrid::new(8, 80);
        grid.feed(b"\x1b[1;1Hplain\r\n\x1b[41mfocused\x1b[0m");
        let styled = grid.styled_snapshot();
        let span = styled
            .spans
            .iter()
            .find(|span| span.row == 1)
            .expect("focused background");
        assert_eq!(span.background, ScreenBackground::Indexed(1));
        assert_eq!((span.start_col, span.end_col), (0, 7));
        // 普通行是默认背景 —— 与焦点行**分得开**。
        let plain = styled
            .spans
            .iter()
            .find(|span| span.row == 0)
            .expect("plain background");
        assert_eq!(plain.background, ScreenBackground::Default);
    }

    #[test]
    fn styled_snapshot_columns_are_terminal_cells_for_wide_characters() {
        // 宽字符占**两格**:列区间按终端格算,不是按字符数算。
        let mut grid = ScreenGrid::new(4, 40);
        grid.feed(b"\x1b[1;1H\x1b[42m\xE4\xB8\xAD\xE6\x96\x87\x1b[0m");
        let styled = grid.styled_snapshot();
        let span = styled
            .spans
            .iter()
            .find(|span| span.background == ScreenBackground::Indexed(2))
            .expect("wide background");
        assert_eq!((span.start_col, span.end_col), (0, 4));
        assert_eq!(span.row, 0);
    }

    #[test]
    fn styled_modal_text_columns_exclude_outside_and_clipped_wide_cells() {
        let mut grid = ScreenGrid::new(5, 40);
        grid.feed("外侧  选项e\u{301}  outside".as_bytes());
        let frame = grid.styled_snapshot();
        assert_eq!(frame.text_in_columns(0, 6, 11), "选项e\u{301}");
        assert_eq!(frame.text_in_columns(0, 7, 10), "项");
        assert_eq!(frame.text_in_columns(1, 0, 5), "");
        assert_eq!(frame.text_in_columns(0, 10, 10), "");
        grid.feed("\r\n界\u{301}".as_bytes());
        assert_eq!(grid.styled_snapshot().text_in_columns(1, 1, 2), "");
    }

    #[test]
    fn styled_snapshot_keeps_rows_aligned_with_the_text_lines() {
        // 样式帧的行号必须与正文行号一一对应(**不折叠空行**)——
        // 适配器要按「样式所在行」读正文,行号错位就会读错行。
        let mut grid = ScreenGrid::new(8, 40);
        grid.feed(b"\x1b[1;1Htop\x1b[4;1Hbottom");
        let styled = grid.styled_snapshot();
        let lines: Vec<&str> = styled.text.split('\n').collect();
        assert_eq!(lines[0], "top");
        assert_eq!(lines[1], "");
        assert_eq!(lines[2], "");
        assert_eq!(lines[3], "bottom");
    }

    #[test]
    fn styled_snapshot_binds_the_resize_generation() {
        let mut grid = ScreenGrid::new(24, 80);
        assert_eq!(grid.styled_snapshot().resize_generation, 0);
        grid.set_size(10, 40);
        assert_eq!(grid.styled_snapshot().resize_generation, 1);
    }

    #[test]
    fn observation_fingerprint_binds_frame_cursor_geometry_and_resize() {
        let mut frame = ScreenSnapshot {
            text: "❯ goal".into(),
            cursor_row: 1,
            cursor_col: 6,
            rows: 24,
            cols: 80,
        };
        let original = frame.observation_fingerprint(3);
        assert_eq!(original.len(), 64);
        assert_eq!(original, frame.observation_fingerprint(3));
        frame.text.push_str(" independent output");
        assert_ne!(original, frame.observation_fingerprint(3));
        frame.text = "❯ goal".into();
        frame.cursor_col += 1;
        assert_ne!(original, frame.observation_fingerprint(3));
        frame.cursor_col -= 1;
        frame.rows += 1;
        assert_ne!(original, frame.observation_fingerprint(3));
        frame.rows -= 1;
        assert_ne!(original, frame.observation_fingerprint(4));
    }

    #[test]
    fn styled_snapshot_debug_never_prints_the_screen_body() {
        // 派生 Debug 会把屏幕正文整段写进任何 `{:?}` 输出 —— 正文可能含
        // 用户输入 / 密钥,而样式帧的正文从不被允许离开进程。Debug 只
        // 打印结构元数据(长度 + 区间),不含任何字符。
        let mut grid = ScreenGrid::new(4, 40);
        grid.feed(b"\x1b[1;1HSECRET-BODY\r\n\x1b[42mFOCUS\x1b[0m");
        let styled = grid.styled_snapshot();
        let rendered = format!("{styled:?}");
        assert!(
            !rendered.contains("SECRET-BODY"),
            "Debug must not print the screen body: {rendered}"
        );
        assert!(
            !rendered.contains("FOCUS"),
            "Debug must not print the screen body: {rendered}"
        );
        assert!(rendered.contains("text_len"), "{rendered}");
        assert!(rendered.contains("resize_generation"), "{rendered}");
    }

    #[test]
    fn snapshot_renders_ink_style_redraw() {
        let mut g = ScreenGrid::new(24, 80);
        g.feed(b"\x1b[?1049h"); // TUI 进备用屏幕(vt100 自身也跟踪)
        g.feed(b"\x1b[1;1HStatus: running\x1b[3;5H> ");
        let s = g.snapshot();
        assert!(s.text.starts_with("Status: running"), "{}", s.text);
        assert!(s.text.contains("> "), "{}", s.text);
        // ANSI 1-based row 3 → 0-based row 2;"> " 写完光标在
        // col 7(1-based)= 6(0-based)
        assert_eq!((s.cursor_row, s.cursor_col), (2, 6));
        assert_eq!((s.rows, s.cols), (24, 80));
    }

    #[test]
    fn snapshot_handles_wide_chars_and_color() {
        let mut g = ScreenGrid::new(24, 80);
        g.feed("\x1b[31m中文 标题\x1b[0m".as_bytes());
        let s = g.snapshot();
        assert_eq!(s.text, "中文 标题");
        // 中(2)+文(2)+空格(1)+标(2)+题(2)= 9 列
        assert_eq!(s.cursor_col, 9);
    }

    #[test]
    fn set_size_resizes_live_grid() {
        let mut g = ScreenGrid::new(24, 80);
        g.feed(b"hello");
        g.set_size(10, 40);
        let s = g.snapshot();
        assert_eq!((s.rows, s.cols), (10, 40));
        assert_eq!(s.text, "hello");
    }

    #[test]
    fn resize_generation_bumps_only_on_dimension_change() {
        // E19(2026-09-17):watcher 靠代际把 resize 轮按静止处理 ——
        // 代际必须只在尺寸实际变化时递增;同尺寸重复调用(前端 fit
        // 重入)不递增,parser 重建(record_panic)也不重置。
        let mut g = ScreenGrid::new(24, 80);
        assert_eq!(g.resize_generation(), 0);
        // 同尺寸:不递增
        g.set_size(24, 80);
        assert_eq!(g.resize_generation(), 0);
        // 尺寸变化:递增
        g.set_size(10, 40);
        assert_eq!(g.resize_generation(), 1);
        g.set_size(50, 120);
        assert_eq!(g.resize_generation(), 2);
        // 回到旧尺寸也算一次变化(代际是次数,不是尺寸值)
        g.set_size(10, 40);
        assert_eq!(g.resize_generation(), 3);
        // panic 重建 parser 后保留(vt100 #28 触发路径)
        let mut g = ScreenGrid::new(2, 4);
        let _ = g.set_size(2, 4); // 同尺寸,不递增
        assert_eq!(g.resize_generation(), 0);
        let _ = g.set_size(3, 4);
        assert_eq!(g.resize_generation(), 1);
        let _ = g.feed("你".as_bytes());
        let _ = g.set_size(2, 1); // 变化 → 2
        assert_eq!(g.resize_generation(), 2);
        g.feed(b"\x1b[K").expect("vt100 #28 panic must be reported");
        assert_eq!(g.resize_generation(), 2, "parser 重建不重置代际");
    }

    #[test]
    fn zero_size_is_clamped_not_panics() {
        let mut g = ScreenGrid::new(0, 0);
        g.feed(b"x");
        let s = g.snapshot();
        assert_eq!((s.rows, s.cols), (1, 1));
        assert_eq!(s.text, "x");
    }

    /// 2026-09-11 事故回归(doy/vt100-rust#28,0.16.2 未修):resize 在
    /// 最后一列截断宽字符后,行上残留悬空 wide cell;之后任何 `CSI K`
    /// (`ESC[K`,TUI 每帧重绘都发)触发 `Row::clear_wide` 越界 panic。
    /// kaya 的 dispatcher 线程持 history store 锁喂网格 —— 这个 panic
    /// 会毒化锁并杀死 dispatcher(pane 假死/空白 + terminal_read 报
    /// poisoned lock,实测用户事故)。ScreenGrid 必须吞掉 vt100 的
    /// panic、重置 parser,而不是让它打穿 kaya。
    #[test]
    fn wide_char_resize_truncation_then_erase_does_not_panic() {
        let mut g = ScreenGrid::new(2, 4);
        let _ = g.feed("你".as_bytes());
        let _ = g.set_size(2, 1);
        // pre-fix:vt100 #28 在下一行 index out of bounds。
        let _ = g.feed(b"\x1b[K");
        // panic 已被隔离,网格重置后照常可用。
        let _ = g.feed(b"ok");
        let s = g.snapshot();
        assert_eq!(s.text, "ok");
        assert_eq!((s.rows, s.cols), (2, 1));
    }

    #[test]
    fn wide_char_panic_is_reported_and_parser_reset() {
        let mut g = ScreenGrid::new(2, 4);
        assert!(g.feed("你".as_bytes()).is_none());
        assert!(g.set_size(2, 1).is_none());
        let panic = g.feed(b"\x1b[K").expect("vt100 #28 panic must be reported");
        assert_eq!(panic.op, "feed");
        assert!(
            panic.message.contains("index out of bounds"),
            "{}",
            panic.message
        );
        assert_eq!((panic.rows, panic.cols), (2, 1));
        // 已重置且 pending panic 已 take:后续正常,不重复上报。
        assert!(g.feed(b"ok").is_none());
        assert_eq!(g.snapshot().text, "ok");
    }

    #[test]
    fn panic_reset_preserves_alt_screen_mode() {
        // 重建 parser 不得把 alt-screen 应用悄悄踢回主缓冲区:kaya 的
        // alt_screen 标记在 entry 层独立跟踪,screen_snapshot 仍按它
        // 门控 —— 两者不一致会让 terminal_read 对着主缓冲区取快照。
        let mut g = ScreenGrid::new(2, 4);
        let _ = g.feed(b"\x1b[?1049h");
        assert!(g.alternate_screen());
        let _ = g.feed("你".as_bytes());
        let _ = g.set_size(2, 1);
        g.feed(b"\x1b[K")
            .expect("vt100 #28 must panic in this fixture");
        assert!(g.alternate_screen(), "alt mode must survive parser reset");
        let _ = g.feed(b"\x1b[1;1Hhi");
        assert!(
            g.snapshot().text.contains("hi"),
            "reset grid accepts new frames"
        );
    }

    #[test]
    fn feed_panic_is_not_reported_twice() {
        // feed 的 take 与 watcher 的 drain 共用 pending:先到先得,不得
        // 重复上报;正常 snapshot 不产生 pending。
        let mut g = ScreenGrid::new(2, 4);
        let _ = g.feed("你".as_bytes());
        let _ = g.set_size(2, 1);
        let p = g.feed(b"\x1b[K").expect("panic reported by feed");
        assert_eq!(p.op, "feed");
        assert!(g.take_pending_panic().is_none(), "already taken by feed");
        let _ = g.feed(b"ok");
        let _ = g.snapshot();
        assert!(g.take_pending_panic().is_none());
    }

    /// 输入证明帧必须逐屏幕行取正文:前面一行的软折行不得让
    /// `cursor_row` 指向别的屏幕行(否则输入区 / 布局闸读到错行)。
    #[test]
    fn input_snapshot_keeps_rows_coherent_when_an_earlier_line_soft_wraps() {
        let mut grid = ScreenGrid::new(8, 10);
        // 16 列正文在 10 列宽里折行 → 屏幕行 0 / 1。
        grid.feed(b"\x1b[1;1HABCDEFGHIJKLMNOP");
        // 真实输入锚点在第 3 屏幕行(0 起 row 2),光标落在提示符后。
        grid.feed("\x1b[3;1H❯".as_bytes());
        let raw = grid.input_snapshot();
        assert_eq!(raw.cursor_row, 2, "光标行号是屏幕行号");
        assert_eq!(raw.text.lines().count(), 3, "折行的两行各自成行");
        assert_eq!(raw.text.lines().nth(2), Some("❯"), "光标行能按行号读回");
        // contents() 会把折行并成一行,行号与光标错位 —— 这正是不能用于
        // 输入证明的原因(旧 snapshot() 口径)。
        let legacy = grid.snapshot();
        assert_ne!(
            legacy.text.lines().nth(2),
            Some("❯"),
            "contents 口径的行号不再指向光标所在屏幕行"
        );
    }

    #[test]
    fn snapshot_trims_trailing_blank_lines() {
        let mut g = ScreenGrid::new(24, 80);
        g.feed(b"only one line");
        let s = g.snapshot();
        assert_eq!(s.text, "only one line");
        assert!(!s.text.contains('\n'));
    }

    #[test]
    fn snapshot_collapses_3plus_blank_runs_to_one() {
        // row1 有内容,row2-5 全空(4 个连续空行),row6 有内容
        // → 折叠为 1 个空行。
        let mut g = ScreenGrid::new(24, 80);
        g.feed(b"\x1b[1;1Htop\x1b[6;1Hbottom");
        let s = g.snapshot();
        assert_eq!(s.text, "top\n\nbottom", "{}", s.text);
    }

    #[test]
    fn snapshot_keeps_two_blank_lines() {
        // 2 个连续空行保留:TUI 常用双空行做段落间距,折叠会破坏
        // 布局观感。
        let mut g = ScreenGrid::new(24, 80);
        g.feed(b"\x1b[1;1Htop\x1b[4;1Hbottom");
        let s = g.snapshot();
        assert_eq!(s.text, "top\n\n\nbottom", "{}", s.text);
    }
}
