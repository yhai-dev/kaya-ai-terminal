// crates/kaya-core/src/pty/screen_frame.rs
//
//! 结构化屏幕观察帧(ScreenFrame):**同一 vt100 screen、单次渲染**得到的
//! 正文 + 光标 + 尺寸 + 背景样式 + resize 代际 + 进程内指纹。
//!
//! 与 `ScreenSnapshot` / `StyledRuntimeScreen` 的区别:后两者各取所需
//! (快照文本、样式帧),而 watcher 的一轮观察需要**一份**帧内同时拿到
//! 逐行正文、光标、样式区间与 resize 代际 —— 从两次独立渲染里拼出来的
//! 「正文 + 样式」指向不同的渲染时刻,焦点证据就成了假证据。
//!
//! 坐标不变量:正文**逐屏幕行**取(`styled_screen_text`,不合并折行、
//! 不折叠空行),`styles` 的 `row` 与 `line(row)` 指向同一行正文;
//! legacy 的空行折叠只发生在 `tail()`(兼容旧 `screen_tail` 出口),
//! 不改变帧内的行 / 样式坐标。
//!
//! 隐私:与 ScreenGrid 同款契约 —— 纯内存,只存在进程内;正文不进
//! IPC、日志、审计与持久化。`Debug` 只打印结构元数据,不输出正文。

use std::time::Instant;

use super::screen::{ScreenSnapshot, ScreenStyleSpan};

/// 帧内光标位置(0 起,与 `ScreenSnapshot` 的 cursor_row/cursor_col 同口径)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenCursor {
    pub row: u16,
    pub col: u16,
}

/// 帧内**行区域**(行号 == `ScreenFrame` 逐行正文坐标,`end_row` 开区间)。
///
/// 只描述当前可见帧行的子集;scrollback 不可见、不参与。区域可能
/// 重叠(opencode 的 status_bar 结构锚要求含输入框底边行,见
/// `InteractionWatcher::regions` 文档)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenRegion {
    pub start_row: u16,
    /// 开区间上界(== 区域最后一行 + 1)。
    pub end_row: u16,
}

impl ScreenRegion {
    /// 区域行数(恒 ≥ 0;空区域为 0)。
    pub fn len(&self) -> u16 {
        self.end_row.saturating_sub(self.start_row)
    }
    pub fn is_empty(&self) -> bool {
        self.end_row <= self.start_row
    }
    /// 行号是否落在区域内。
    pub fn contains(&self, row: u16) -> bool {
        row >= self.start_row && row < self.end_row
    }
}

/// 当前帧的**结构化区域划分**(Task 2,2026-11-23 spec):
/// 底部 status/input 锚点先行识别,再定对话框边界;无法确立边界时
/// `dialog = None`(绝不做「整帧 = 一个对话框」的退化)。
///
/// 语义契约(消费方见 `InteractionWatcher` 各判定方法):
/// - `dialog`:锚点 + 结构性证据成立的对话框块(编号选项序列或既有
///   问题面板结构)。**活动与否另由 `active_dialog` 判定**(当前输入
///   锚点落在对话框之下 = 已关闭)。busy 否决排除该区域(已关闭对话框
///   的旧内容不得否决 idle)。
/// - `input`:当前输入锚点行(idle_patterns 命中行,单行区域)。
/// - `status_bar`:底部状态行(逐行命中 status_patterns 的连续底部行,
///   或 opencode 式「状态行 + 输入框底边」跨行结构锚的最小底部窗口)。
///   `parse_ui_status` 只消费该区域。
/// - `workspace`:底部带之上的正文区(`[0, input/status 起点)`)。
///   只用于 busy 否决与 status 候选,不用于中断/结果/失败原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenRegions {
    pub dialog: Option<ScreenRegion>,
    pub input: Option<ScreenRegion>,
    pub status_bar: Option<ScreenRegion>,
    pub workspace: ScreenRegion,
}

/// **同一 vt100 screen、单次渲染**的协调观察帧。
///
/// 正文(`text`)逐屏幕行取、不折叠空行:`styles` 的 `row` 与
/// `line(row)` 永远指向同一行正文。legacy 的空行折叠只发生在
/// [`ScreenFrame::tail`](兼容旧 `screen_tail` 出口),不进入帧内坐标。
///
/// 隐私:正文只留进程内;`Debug` 不输出正文。
#[derive(Clone)]
pub struct ScreenFrame {
    /// 逐屏幕行正文(行号 == 屏幕行号;尾部空行已裁)。
    pub text: String,
    /// **同一次渲染**读出的 `contents()` 口径正文(折行并入下一行):
    /// legacy `tail()` / 观察指纹 / `RuntimeIdleProof` 消费这份口径,
    /// 与 Task 1 之前的 `snapshot().text` 逐字同语义;逐行 `text` 只服务
    /// 区域/样式坐标。帧私有,不单独出口。
    ///
    /// `from_snapshot` 组装的帧例外:调用方只持有逐行快照,`wrapped_text`
    /// 与逐行正文同值,`tail()` 不提供 legacy 折行语义(这类帧只用于
    /// 区域 / 输入区判定与指纹复验)。
    pub(crate) wrapped_text: String,
    /// 采样时的光标位置。
    pub cursor: ScreenCursor,
    /// 隔离验收记录同一网格的终端光标模式，快照重建帧无此证据。
    #[cfg(feature = "isolated-test")]
    pub cursor_hidden: Option<bool>,
    /// 采样时的网格尺寸。
    pub rows: u16,
    pub cols: u16,
    /// 采样时的 resize 代际(与正文/样式同一次渲染读出)。
    pub resize_generation: u64,
    /// 采样时刻(由调用方在持 grid 锁时取)。
    pub captured_at: Instant,
    /// 进程内帧指纹(正文 + 光标 + 尺寸 + resize 代际的 SHA-256)。正文
    /// 口径随来源:`observation_frame` 用 contents 折行口径,`from_snapshot`
    /// 用逐屏幕行快照 —— 指纹只在**同来源**之间比较,绝不跨口径对比。
    /// 只传 hash,不持久化或发送原始画面。
    pub frame_fingerprint: String,
    /// 逐行背景样式区间;渲染路径 panic 时为 `None`(空帧不补旧样式)。
    pub styles: Option<Vec<ScreenStyleSpan>>,
}

impl ScreenFrame {
    /// panic 兜底帧:正文空、无样式、光标归零,尺寸与代际保留
    /// (网格生命周期的属性,不是 parser 内部状态)。绝不复用旧帧数据。
    pub(crate) fn empty(
        rows: u16,
        cols: u16,
        resize_generation: u64,
        captured_at: Instant,
    ) -> Self {
        let fingerprint = Self::fingerprint(
            "",
            ScreenCursor { row: 0, col: 0 },
            rows,
            cols,
            resize_generation,
        );
        ScreenFrame {
            text: String::new(),
            wrapped_text: String::new(),
            cursor: ScreenCursor { row: 0, col: 0 },
            #[cfg(feature = "isolated-test")]
            cursor_hidden: None,
            rows,
            cols,
            resize_generation,
            captured_at,
            frame_fingerprint: fingerprint,
            styles: None,
        }
    }

    /// 由一次已渲染的 `ScreenSnapshot` 组装帧(无样式)。
    ///
    /// 仅用于「原帧在更早的持锁窗口渲染、此刻只剩快照」的场景(如运行时
    /// 配置收尾的 related-frame 登记)。**快照必须逐屏幕行取正文**
    /// (`ScreenGrid::input_snapshot` 口径):帧行号、`cursor` 与样式都按
    /// 屏幕行编号,`contents()` 口径的软折行合并会破坏三者对应关系,不得
    /// 传入。帧身份(指纹/光标/尺寸/代际)与该快照逐字一致。
    ///
    /// 这类帧只用于区域 / 输入区判定(与指纹复验),不用于 `tail()` 的
    /// legacy 折行正文语义。
    pub fn from_snapshot(
        snapshot: &ScreenSnapshot,
        resize_generation: u64,
        captured_at: Instant,
    ) -> Self {
        ScreenFrame {
            text: snapshot.text.clone(),
            wrapped_text: snapshot.text.clone(),
            cursor: ScreenCursor {
                row: snapshot.cursor_row,
                col: snapshot.cursor_col,
            },
            #[cfg(feature = "isolated-test")]
            cursor_hidden: None,
            rows: snapshot.rows,
            cols: snapshot.cols,
            resize_generation,
            captured_at,
            frame_fingerprint: snapshot.observation_fingerprint(resize_generation),
            styles: None,
        }
    }

    /// 测试夹具构造:`text` 直接作为帧正文(逐行坐标即输入行坐标),
    /// resize 代际显式传入。`#[doc(hidden)] pub` 而非 `#[cfg(test)]`
    /// —— src-tauri 等下游 crate 的测试夹具也走同一入口,kaya-core
    /// 被依赖编译时不带 `cfg(test)`,真正的 `#[cfg(test)]` 版本到不了
    /// 下游。生产路径只允许 `ScreenGrid::observation_frame` /
    /// `ScreenFrame::from_snapshot`。
    #[doc(hidden)]
    pub fn for_test(text: impl Into<String>, resize_generation: u64) -> Self {
        Self::for_test_with_cursor(text, resize_generation, 0, 0)
    }

    /// 测试夹具构造(带光标坐标,2026-11-23 Task 3):输入区证明
    /// (`InputState::Empty` 要求光标落在输入锚点行)需要光标证据;
    /// 无光标语义的旧夹具继续走 `for_test`(光标 (0,0))。
    #[doc(hidden)]
    pub fn for_test_with_cursor(
        text: impl Into<String>,
        resize_generation: u64,
        cursor_row: u16,
        cursor_col: u16,
    ) -> Self {
        let text = text.into();
        // 夹具不建模折行:contents 口径与逐行正文同值。
        let wrapped_text = text.clone();
        let rows = text.lines().count().clamp(1, u16::MAX as usize) as u16;
        let cols = text
            .lines()
            .map(|line| line.chars().count())
            .max()
            .unwrap_or(0)
            .clamp(0, u16::MAX as usize) as u16;
        let cursor = ScreenCursor {
            row: cursor_row,
            col: cursor_col,
        };
        let fingerprint = Self::fingerprint(&wrapped_text, cursor, rows, cols, resize_generation);
        ScreenFrame {
            text,
            wrapped_text,
            cursor,
            #[cfg(feature = "isolated-test")]
            cursor_hidden: None,
            rows,
            cols,
            resize_generation,
            captured_at: Instant::now(),
            frame_fingerprint: fingerprint,
            styles: None,
        }
    }

    /// 取一行的正文(行号 == 屏幕行号);帧外(含尾部已裁空行)返回 None。
    pub fn line(&self, row: u16) -> Option<&str> {
        self.text.split('\n').nth(usize::from(row))
    }

    /// legacy 观察尾部:基于**同一次渲染的 contents 口径正文**(折行并入
    /// 下一行,与旧 `snapshot().text` 逐字同语义)先按旧 `screen_tail`
    /// 口径折叠 3+ 连续空行为 1,再取最后 `lines` 行。折叠**只**发生在
    /// 这里 —— 帧内行 / 样式坐标永远不被折叠(适配器按「样式所在行」
    /// 读正文)。观察指纹与 `RuntimeIdleProof` 与这份口径同域。
    ///
    /// 仅对 `observation_frame` / 测试夹具成立;`from_snapshot` 帧只有
    /// 逐行快照,不承诺折行合并语义。
    pub fn tail(&self, lines: usize) -> String {
        let collapsed = super::screen::collapse_blank_runs(&self.wrapped_text);
        crate::pty::interaction_watch::runtime_screen_tail(&collapsed, lines)
    }

    /// 帧指纹:**唯一实现**是 `ScreenSnapshot::observation_fingerprint`
    /// (Task 3,2026-11-23 spec 收敛重复实现)—— 这里只把帧的组成部分
    /// 组装成一份等价快照再委托,哈希域(domain / 字段序 / 尺寸+代际)
    /// 与相位快照逐字一致。消费方是 tail 语义,故正文取 contents 口径
    /// (折行视图),与逐行坐标视图无关。
    fn fingerprint(
        text: &str,
        cursor: ScreenCursor,
        rows: u16,
        cols: u16,
        resize_generation: u64,
    ) -> String {
        ScreenSnapshot {
            text: text.to_owned(),
            cursor_row: cursor.row,
            cursor_col: cursor.col,
            rows,
            cols,
        }
        .observation_fingerprint(resize_generation)
    }
}

/// **不打印正文**的 Debug(与 `StyledRuntimeScreen` 同款纪律):
/// 正文可能含用户输入 / 密钥,只打印结构元数据(长度 + 坐标 + 代际 +
/// 样式区间数),不含任何字符。`Instant` 无 Debug 实现,采样时刻不进
/// Debug 输出。
impl std::fmt::Debug for ScreenFrame {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ScreenFrame")
            .field("text_len", &self.text.len())
            .field("wrapped_text_len", &self.wrapped_text.len())
            .field("cursor", &self.cursor)
            .field("rows", &self.rows)
            .field("cols", &self.cols)
            .field("resize_generation", &self.resize_generation)
            .field("frame_fingerprint", &self.frame_fingerprint)
            .field("styles", &self.styles)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use crate::pty::screen::{ScreenBackground, ScreenGrid};
    use crate::pty::screen_frame::{ScreenCursor, ScreenFrame};
    use std::time::Instant;

    /// 24×80 网格 + 折行 + 对话框 + 输入区:帧行数、光标坐标与样式行号
    /// 必须一一对应(同一渲染 pass 的同一份坐标系)。
    #[test]
    fn frame_rows_cursor_and_styles_share_coordinates() {
        let mut grid = ScreenGrid::new(24, 80);
        grid.feed(b"\x1b[1;1HTOPLINE");
        // 13 列正文在 80 列里不折行,这里用窄网格折行场景另测;对话框:
        grid.feed(b"\x1b[2;1H\x1b[43mLONGMODELNAME");
        grid.feed(b"\x1b[4;1H\x1b[42mFOCUS\x1b[0m");
        // 输入区:正文 + 光标落在同一行。
        grid.feed(b"\x1b[5;1H> input\x1b[5;4H");
        let frame = grid.observation_frame(Instant::now());
        assert_eq!((frame.rows, frame.cols), (24, 80));
        assert_eq!(
            frame.cursor,
            ScreenCursor { row: 4, col: 3 },
            "光标坐标与帧行同一坐标系"
        );
        assert_eq!(frame.line(0), Some("TOPLINE"));
        assert_eq!(frame.line(3), Some("FOCUS"));
        assert_eq!(frame.line(4), Some("> input"));
        assert_eq!(
            frame.line(frame.cursor.row),
            Some("> input"),
            "光标所在行必须能经 line() 读回"
        );
        assert_eq!(frame.line(5), None, "尾部空行已裁,帧外行返回 None");
        // 样式区间的 row 指向**同一行**正文。
        let focus = frame
            .styles
            .as_ref()
            .expect("正常帧必须带样式")
            .iter()
            .find(|span| span.background == ScreenBackground::Indexed(2))
            .expect("focused background");
        assert_eq!(frame.line(focus.row), Some("FOCUS"));
        let model = frame
            .styles
            .as_ref()
            .unwrap()
            .iter()
            .find(|span| span.background == ScreenBackground::Indexed(3))
            .expect("model row background");
        assert_eq!(frame.line(model.row), Some("LONGMODELNAME"));
    }

    #[test]
    fn frame_keeps_wrapped_rows_as_separate_lines() {
        let mut grid = ScreenGrid::new(4, 10);
        grid.feed(b"\x1b[1;1HABCDEFGHIJKLMNOP");
        grid.feed(b"\x1b[3;1H\x1b[42mFOCUS\x1b[0m");
        let frame = grid.observation_frame(Instant::now());
        assert_eq!(frame.line(0), Some("ABCDEFGHIJ"));
        assert_eq!(frame.line(1), Some("KLMNOP"));
        assert_eq!(frame.line(2), Some("FOCUS"));
        let span = frame
            .styles
            .as_ref()
            .unwrap()
            .iter()
            .find(|span| span.background == ScreenBackground::Indexed(2))
            .expect("focused background");
        assert_eq!(span.row, 2);
        assert_eq!(frame.line(span.row), Some("FOCUS"));
    }

    #[test]
    fn frame_wide_char_columns_match_terminal_cells() {
        // 宽字符占两格:样式区间按终端格计,正文按字符计,两者都出自
        // 同一次渲染,坐标不能互相矛盾。
        let mut grid = ScreenGrid::new(4, 40);
        grid.feed(b"\x1b[1;1H\x1b[42m\xE4\xB8\xAD\xE6\x96\x87\x1b[0m");
        let frame = grid.observation_frame(Instant::now());
        assert_eq!(frame.text, "中文");
        assert_eq!(frame.cursor.col, 4);
        let span = frame
            .styles
            .as_ref()
            .unwrap()
            .iter()
            .find(|span| span.background == ScreenBackground::Indexed(2))
            .expect("wide background");
        assert_eq!((span.start_col, span.end_col), (0, 4));
    }

    #[test]
    fn frame_text_and_styles_come_from_one_render_pass() {
        // 「正文 + 样式」若由 snapshot() 与 styled_snapshot() 两次渲染
        // 拼接,中间可能插入一次 feed,样式行号就指向旧正文 —— 单次渲染
        // 的同帧坐标是硬不变量,这里直接锁死行号对应关系。
        let mut grid = ScreenGrid::new(8, 40);
        grid.feed(b"\x1b[1;1Htop\x1b[4;1H\x1b[44mbottom\x1b[0m");
        let frame = grid.observation_frame(Instant::now());
        let line_count = frame.text.split('\n').count();
        // 正文覆盖到的行:样式行号必须落在帧正文行内(行号错位就读错行)。
        for span in frame.styles.as_ref().unwrap() {
            if usize::from(span.row) < line_count {
                assert!(
                    frame.line(span.row).is_some(),
                    "样式行号必须落在帧正文行内: {span:?}"
                );
            }
        }
        let blue = frame
            .styles
            .as_ref()
            .unwrap()
            .iter()
            .find(|span| span.background == ScreenBackground::Indexed(4))
            .expect("blue background");
        assert_eq!(frame.line(blue.row), Some("bottom"));
        // 帧内行坐标不被 legacy 折叠干扰(中间两行空行保留)。
        assert_eq!(frame.line(1), Some(""));
    }

    #[test]
    fn resize_bumps_generation_and_changes_fingerprint() {
        let mut grid = ScreenGrid::new(24, 80);
        grid.feed(b"\x1b[1;1Hstatic");
        let first = grid.observation_frame(Instant::now());
        grid.set_size(10, 40);
        let second = grid.observation_frame(Instant::now());
        assert_eq!(second.resize_generation, 1);
        assert_eq!((second.rows, second.cols), (10, 40));
        assert_ne!(
            first.frame_fingerprint, second.frame_fingerprint,
            "resize 后帧指纹必须变化(代际已绑定进指纹)"
        );
        // 尺寸代际回到原值也不行:指纹是帧身份,不是当前尺寸的快照。
        assert_eq!(first.frame_fingerprint.len(), 64);
    }

    #[test]
    fn fingerprint_binds_cursor_not_just_text() {
        let mut grid = ScreenGrid::new(4, 40);
        grid.feed(b"ab");
        let with_cursor = grid.observation_frame(Instant::now());
        grid.feed(b"\x1b[1;1H");
        let home = grid.observation_frame(Instant::now());
        assert_eq!(with_cursor.text, home.text);
        assert_ne!(with_cursor.cursor.col, home.cursor.col);
        assert_ne!(
            with_cursor.frame_fingerprint, home.frame_fingerprint,
            "正文相同、光标不同也必须是不同帧"
        );
    }

    #[test]
    fn panic_reset_never_serves_stale_frame_content() {
        // doy/vt100-rust#28 事故回归:panic 后 parser 被重置,后续
        // observation_frame 必须给重置后的(空)画面,绝不复用 panic 前
        // 的旧帧内容。
        let mut grid = ScreenGrid::new(2, 8);
        grid.feed("你".as_bytes());
        let _ = grid.set_size(2, 1);
        let panic = grid
            .feed(b"\x1b[K")
            .expect("vt100 #28 panic must be reported");
        assert_eq!(panic.op, "feed");
        let frame = grid.observation_frame(Instant::now());
        assert!(
            !frame.text.contains('你'),
            "重置后的帧不得泄漏 panic 前内容: {:?}",
            frame.text
        );
        assert_eq!(frame.cursor, ScreenCursor { row: 0, col: 0 });
    }

    #[test]
    fn empty_frame_is_unknown_with_no_styles() {
        // 渲染路径被 catch_unwind 吞掉 panic 时的兜底帧:正文空、无样式、
        // 代际保留(网格生命周期的属性,不是 parser 内部状态)。
        let frame = ScreenFrame::empty(24, 80, 7, Instant::now());
        assert!(frame.text.is_empty());
        assert_eq!(frame.cursor, ScreenCursor { row: 0, col: 0 });
        assert_eq!((frame.rows, frame.cols), (24, 80));
        assert_eq!(frame.resize_generation, 7);
        assert!(frame.styles.is_none(), "panic 兜底帧必须无样式");
        assert_eq!(frame.frame_fingerprint.len(), 64);
        assert_eq!(
            frame.frame_fingerprint,
            ScreenFrame::empty(24, 80, 7, Instant::now()).frame_fingerprint,
            "空帧指纹确定性的(同一兜底形状同一指纹)"
        );
    }

    #[test]
    fn tail_applies_legacy_blank_folding_but_frame_lines_do_not() {
        // row0 = top,row1-4 空,row5 = bottom:帧内行坐标保留空行
        // (line(1) 是空串),legacy 折叠(3+ 连续空行 → 1)只发生在
        // tail(),供旧 screen_tail 出口兼容。
        let mut grid = ScreenGrid::new(24, 80);
        grid.feed(b"\x1b[1;1Htop\x1b[6;1Hbottom");
        let frame = grid.observation_frame(Instant::now());
        assert_eq!(frame.line(0), Some("top"));
        assert_eq!(frame.line(1), Some(""));
        assert_eq!(frame.line(4), Some(""));
        assert_eq!(frame.line(5), Some("bottom"));
        assert_eq!(frame.tail(15), "top\n\nbottom");
        assert_eq!(frame.tail(1), "bottom");
        assert_eq!(frame.tail(0), "");
        // 帧正文本身不被折叠:行号与屏幕行号一一对应。
        assert_eq!(frame.text.split('\n').count(), 6);
    }

    #[test]
    fn wrapped_tail_preserves_contents_semantics_for_fingerprint() {
        // Task 2(2026-11-23 spec):legacy `contents()` tail 语义(折行并入
        // 下一行)经**同一 vt100 screen、同一次渲染**的帧私有折行文本保留
        // —— tail()/观察指纹/RuntimeIdleProof 消费这份 contents 口径,而
        // 行/样式坐标仍逐屏幕行(不合并折行)。一次渲染,两种视图。
        let mut grid = ScreenGrid::new(12, 10);
        grid.feed(b"\x1b[1;1HABCDEFGHIJKLMNOP");
        grid.feed(b"\x1b[4;1H\x1b[42mFOCUS\x1b[0m");
        let frame = grid.observation_frame(Instant::now());
        // 行坐标:折行仍分两行(区域/样式坐标的唯一来源)。
        assert_eq!(frame.line(0), Some("ABCDEFGHIJ"));
        assert_eq!(frame.line(1), Some("KLMNOP"));
        // tail 口径:折行并入下一行(contents 语义),与旧 snapshot().text
        // 的 tail 逐字一致(中间一行空行保留,不被 legacy 折叠)。
        assert_eq!(frame.tail(15), "ABCDEFGHIJKLMNOP\n\nFOCUS");
        let snapshot = grid.snapshot();
        assert_eq!(
            frame.tail(15),
            crate::pty::interaction_watch::runtime_screen_tail(
                snapshot.text.trim_end_matches('\n'),
                15
            ),
            "帧 tail 必须与旧 contents() 口径逐字一致"
        );
        // 帧指纹消费 contents 口径正文(同一帧的折行视图),不再随逐行
        // 视图分裂。
        let mut grid2 = ScreenGrid::new(12, 10);
        grid2.feed(b"\x1b[1;1HABCDEFGHIJKLMNOP");
        grid2.feed(b"\x1b[4;1H\x1b[42mFOCUS\x1b[0m");
        let frame2 = grid2.observation_frame(Instant::now());
        assert_eq!(
            frame.frame_fingerprint, frame2.frame_fingerprint,
            "同一画面(同一渲染口径)必须同一帧指纹"
        );
    }

    #[test]
    fn frame_fingerprint_is_snapshot_observation_fingerprint() {
        // Task 3(2026-11-23 spec):帧指纹与相位快照的
        // `ScreenSnapshot::observation_fingerprint` 是**同一实现** ——
        // 同一渲染(contents 口径正文 + 光标 + 尺寸 + 代际)必须给出
        // 逐字相同的哈希,不再存在两套并行实现漂移的空间。
        let mut grid = ScreenGrid::new(12, 10);
        grid.feed(b"\x1b[1;1HABCDEFGHIJKLMNOP");
        grid.feed(b"\x1b[4;1H\x1b[42mFOCUS\x1b[0m");
        let frame = grid.observation_frame(Instant::now());
        let snapshot = grid.snapshot();
        assert_eq!(
            frame.frame_fingerprint,
            snapshot.observation_fingerprint(frame.resize_generation),
            "帧指纹必须逐字等于相位快照 observation_fingerprint"
        );
        // 光标移动 → 两侧同步变化(同一哈希域)。
        grid.feed(b"\x1b[6;1H");
        let moved = grid.observation_frame(Instant::now());
        let moved_snapshot = grid.snapshot();
        assert_eq!(
            moved.frame_fingerprint,
            moved_snapshot.observation_fingerprint(moved.resize_generation)
        );
        assert_ne!(moved.frame_fingerprint, frame.frame_fingerprint);
    }

    #[test]
    fn frame_debug_never_prints_the_screen_body() {
        let mut grid = ScreenGrid::new(4, 40);
        grid.feed(b"\x1b[1;1HSECRET-BODY\r\n\x1b[42mFOCUS\x1b[0m");
        let frame = grid.observation_frame(Instant::now());
        let rendered = format!("{frame:?}");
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
}
