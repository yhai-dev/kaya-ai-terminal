// crates/kaya-core/src/pty/interaction_watch.rs
//
//! B 工作流(2026-08-16):交互等待主动感知(纯核心)。
//! src-tauri 的常驻 glue 每 ~2s 喂一轮 TabObservation(白名单前台 +
//! alt-screen 快照尾部),本模块做状态机:Idle → Waiting(excerpt) →
//! Idle,仅迁移与 excerpt 变化时产出事件。匹配模式来自 catalog 的
//! per-CLI interaction_patterns。coding 模式另加 busy↔idle 状态感知:
//! 画面连续 IDLE_THRESHOLD 轮无变化且尾部命中 idle_patterns 时发一次
//! Idle 事件;报过 Idle 后画面再次变化时发一次 Busy 事件(2026-08-21,
//! chat 发出指令后靠这对迁移获知对方「开工了 / 干完了」,监控闭环)。
//! 2026-08-21 起另加前台 agent 出现/退出迁移(AgentAppeared /
//! AgentExited):agent 进程退出(前台回 shell)此前零事件,chat 的
//! agentTarget 绑定残留、每回合继续喂过期事实;详见 poll 内注释。
//! 硬边界:本模块只「感知」,永远不替用户回答 CLI 的确认。
//! 2026-09-01:idle 判定增加 busy_patterns 否决项(catalog per-agent)——
//! 尾部命中「仍在工作」的静态指示(如 kimi-code 的 `[N tasks running]`)
//! 时,静止 + idle_patterns 命中也不报 Idle;Idle 事件摘要改取输入框
//! 上方的实质内容(尾部 3 行对输入框常驻的 TUI 恒为状态栏噪音)。
//! 2026-09-17(E19 修复):resize 成为一等信号。窗口拖动 / AgentsSidebar
//! 开合触发 resize_shell → vt100 set_size 重排换行 + TUI 收 SIGWINCH
//! 重绘,tail hash 随之改变,此前被当作「画面动了 = 对方开工」——已报
//! Idle 的 tab 误发 Busy、静止计数清零后 10s 又误发 Idle,每个迁移经
//! 前端 handleCodingInteraction 各起一次 host 回合(resize 一次 =
//! ≥3 次自动回合;2026-09-22 P0-1 起 Busy 不再起回合、只做事实
//! 记录,但误发 Idle 仍起,代际判定依旧必要)。观察携带 ScreenGrid
//! 的 resize 代际
//! (TabObservation::resize_generation):「hash 变了但代际也变」的轮次
//! 只重置静止计数、不置 idle_armed、不发 Busy,把 resize 当静止处理,
//! 直到出现一次无代际变化的内容变化(真实活动最迟下一轮被识别,
//! 代价 ≤1 轮 × 2s)。
//! 已知残余窗口(v2.3.3 review R1):SIGWINCH 重绘字节若晚到下一个
//! watcher 轮(>2s 或相位不巧),该轮 hash 变、代际已不再变,会按
//! 真实活动处理 —— 可能误发一次 Busy(2026-09-22 P0-1 起 Busy
//! 不起 host 回合,代价只是侧栏状态翻转,有界);waiting 指纹同
//! 口径的镜像窗口见 waiting_resize_gen 注释。

use std::borrow::Cow;
use std::collections::HashMap;

use regex::Regex;

use crate::agents::catalog::Catalog;
pub use crate::agents::observation::screen::*;
use crate::pty::screen_frame::{ScreenFrame, ScreenRegion, ScreenRegions};

/// legacy 观察尾部取尾行数(2026-08-16 起 = 15):`TabObservation` 不再
/// 缓存尾部正文后,所有「尾部口径」消费方统一经
/// `obs.frame.tail(OBSERVATION_TAIL_LINES)` 现场派生(折叠只发生在
/// `ScreenFrame::tail()` 一处,语义与旧私有 `screen_tail` 字段逐字一致)。
pub const OBSERVATION_TAIL_LINES: usize = 15;

/// 一轮观察:一个 tab 的白名单前台 agent + 同帧观察帧。
/// agent_id 由上游(driving_roster::build_rows)判好,本模块不重新识别;
/// 帧正文为空串 = 无画面/非 TUI/快照缺失。
pub struct TabObservation {
    pub tab_id: String,
    pub agent_id: Option<String>,
    /// 结构化观察帧(2026-11-23,Task 1):正文 + 光标 + 样式 + resize
    /// 代际出自 ScreenGrid 的**同一次渲染**,不折叠空行;行号 / 样式
    /// 坐标是后续任务焦点证据的唯一来源。帧本身纯内存,不上 wire。
    /// 所有 legacy 尾部口径的消费经 `frame.tail(OBSERVATION_TAIL_LINES)`
    /// 派生(Task 3,删除临时 `screen_tail` 双正文出口,单一来源)。
    pub frame: crate::pty::screen_frame::ScreenFrame,
    /// 画面网格的 resize 代际(2026-09-17,E19):ScreenGrid 每次尺寸
    /// 实际变化单调递增。busy/idle 与 waiting 指纹判定用它区分「resize
    /// 重排/重绘导致的 tail 变化」与「真实内容变化」;采集端与快照在
    /// 同一把 grid 锁内读出,归因无竞态窗口。由 `from_frame` 从帧复制
    /// (同一次采样),不允许与 frame.resize_generation 独立设置。
    pub resize_generation: u64,
    /// 与此帧前后同源采样的前台实例，不上事件wire。
    pub instance_generation: Option<String>,
    /// 前台识别不确定(2026-10-01,见 agents::running::FgMatch):陈旧 fg
    /// pgid / 祖先链断链 / ps 快照空洞 / 无探测句柄。Some 时本模块
    /// 整轮跳过该 tab(不迁前台状态、不计退出去抖、不评估 waiting /
    /// busy/idle/状态栏)——「识别不到」不等于「agent 退出」;实测
    /// kimi 2.1.1 启动期的识别空洞曾 90s 内抖动 5 次 Exited/Appeared,
    /// 侧栏卡片闪没、实例号虚增。agent_id 此时恒为 None。
    pub fg_unknown: Option<crate::agents::running::FgUnknown>,
}

impl TabObservation {
    /// 生产与测试的**唯一**构造入口(Task 3 起):观察正文只由 `frame`
    /// 表达,legacy 尾部口径一律经 `frame.tail(OBSERVATION_TAIL_LINES)`
    /// 现场派生,不再缓存第二份正文。resize 代际从帧复制(同一次采样)。
    pub fn from_frame(
        tab_id: String,
        agent_id: Option<String>,
        frame: crate::pty::screen_frame::ScreenFrame,
        instance_generation: Option<String>,
        fg_unknown: Option<crate::agents::running::FgUnknown>,
    ) -> Self {
        let resize_generation = frame.resize_generation;
        TabObservation {
            tab_id,
            agent_id,
            frame,
            resize_generation,
            instance_generation,
            fg_unknown,
        }
    }
}

/// RuntimeIdleProof 的全局单调签发序号源(Task 6N fix round 4)。
/// 每次 watcher 重新签发证明都取新号;跨实例/跨 tab 共享同一计数器
/// (单调性只需要「后签发 > 先签发」,不要求连续)。Relaxed 足够:序号
/// 只与自身历史比较,不与其它内存序协调。
static IDLE_PROOF_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn next_idle_proof_seq() -> u64 {
    IDLE_PROOF_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
}

/// 只留在Rust内存的空闲帧证明；Debug也不暴露指纹/代号。
#[derive(Clone)]
pub struct RuntimeIdleProof {
    pub agent_id: String,
    instance_generation: String,
    tail_fingerprint: u64,
    resize_generation: u64,
    sampled_at: std::time::Instant,
    /// 全局单调签发序号(每次 `runtime_idle_proof` 重新签发都取新号)。
    /// Task 6N fix round 4:验收链用它区分「探测前旧证明」与「探测后按
    /// 当前帧重签的新证明」——同指纹饱和重渲染下 timestamp/fingerprint
    /// 都不可区分,序号是唯一可靠的「新采样」判据。纯结构元数据,不进
    /// 逻辑身份(PartialEq 不含它:同帧重复观察仍是同一份证明)。
    sample_seq: u64,
}
// 证明的逻辑身份不含采样时刻；重复观察仍刷新时效。
impl PartialEq for RuntimeIdleProof {
    fn eq(&self, other: &Self) -> bool {
        self.agent_id == other.agent_id
            && self.instance_generation == other.instance_generation
            && self.tail_fingerprint == other.tail_fingerprint
            && self.resize_generation == other.resize_generation
    }
}
impl Eq for RuntimeIdleProof {}
impl std::fmt::Debug for RuntimeIdleProof {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeIdleProof").finish_non_exhaustive()
    }
}
impl RuntimeIdleProof {
    /// watcher正常每2s采样；超过四轮未刷新时不再作为派发依据。
    pub fn is_fresh(&self) -> bool {
        self.is_fresh_at(std::time::Instant::now())
    }

    fn is_fresh_at(&self, now: std::time::Instant) -> bool {
        now.saturating_duration_since(self.sampled_at) <= std::time::Duration::from_secs(8)
    }
    pub fn matches(&self, agent: &str, generation: &str, tail: &str, resize: u64) -> bool {
        self.agent_id == agent
            && self.instance_generation == generation
            && self.tail_fingerprint == runtime_tail_fingerprint(tail)
            && self.resize_generation == resize
    }
    /// 全局单调签发序号(只增不减;每次重新签发都换新号)。
    pub fn sample_seq(&self) -> u64 {
        self.sample_seq
    }
    /// 采样时刻至今的年龄(结构元数据,供只读状态查询做诊断;不含帧内容)。
    pub fn sampled_age(&self) -> std::time::Duration {
        self.sampled_at.elapsed()
    }
}
pub fn runtime_screen_tail(text: &str, lines: usize) -> String {
    let rows: Vec<_> = text.lines().collect();
    rows[rows.len().saturating_sub(lines)..].join("\n")
}
fn runtime_tail_fingerprint(text: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(&runtime_screen_tail(text, OBSERVATION_TAIL_LINES), &mut h);
    std::hash::Hasher::finish(&h)
}

#[derive(Debug, PartialEq)]
pub enum InteractionEvent {
    Waiting {
        tab_id: String,
        agent_id: String,
        excerpt: String,
    },
    Resolved {
        tab_id: String,
    },
    /// coding 模式:画面连续 IDLE_THRESHOLD 轮无变化且尾部匹配 agent 的
    /// idle_patterns → busy→idle 迁移,只发一次。
    Idle {
        tab_id: String,
        agent_id: String,
        excerpt: String,
    },
    /// coding 模式:idle→busy 迁移(2026-08-21)——报过 Idle 之后画面再次
    /// 变化(对方开始/继续处理),只发一次。监控闭环的另一半:chat 发完
    /// 指令后靠 Busy + Idle 两个迁移获知对方「开工了 / 干完了」,busy
    /// 期间本身不发事件(画面在动 = 正在干活,无需打扰)。
    /// 2026-09-17 起携带 excerpt(开工那一刻的画面摘要,activity_excerpt
    /// 口径):侧栏卡片 / @ 菜单对 running 态展示「正在做什么」概况;
    /// 语义是「开工时的最近内容」,不是持续刷新的实况。
    Busy {
        tab_id: String,
        agent_id: String,
        excerpt: String,
    },
    /// 前台 agent 出现(2026-08-21):该 tab 前轮已观察过且前台非白名单
    /// agent(None),本轮识别到白名单 agent → None→Some 迁移。
    /// 协作 Agent 的首轮观察只建基线，Chat 靠 coding_targets / waiting
    /// 感知存量。AGY 只靠前台事实建卡，首次观察到即发。
    AgentAppeared {
        tab_id: String,
        agent_id: String,
    },
    /// 前台 agent 退出/切换(2026-08-21):前轮 Some(old),本轮 None
    /// (进程退出回 shell)或换成另一个 agent → 发 Exited 带原 agent_id。
    /// AGY 在确认无前台实例时直接退出。其它 Agent 的 None 有去抖，
    /// ps 单轮瞬时失败(全 tab 翻
    /// None)不会让每个活着的 tab 误报退出;连续 ≥FG_EXIT_DEBOUNCE_ROUNDS
    /// 轮 None 才当「真退出」(详见 poll 内注释)。tmux 内运行 / Ctrl-Z
    /// 挂起导致的持续识别盲区仍表现为 Exited,这是可接受的保守语义
    /// (宁可误报退出,不让 chat 把过期绑定当事实继续喂 LLM;agent 真
    /// 回来时 Appeared 修正)。切换(Some→Some 不同 agent)不走去抖,
    /// 立即发。
    AgentExited {
        tab_id: String,
        agent_id: String,
    },
    /// 运行状态行变化(2026-09-20):从快照尾部按 catalog status_patterns
    /// 解析出的「模型 / thinking 档位 / 权限模式 / context 用量」较上轮
    /// 有变化时发一次(值不变不发,防 context% 高频刷新刷屏;首轮观察
    /// 即发,让侧栏不用等到下一次变化)。与 Waiting/Idle/Busy 正交 ——
    /// 状态行在等待/空闲/忙碌各态都在屏上。
    StatusUpdate {
        tab_id: String,
        agent_id: String,
        status: AgentUiStatus,
    },
}

/// 交互确认菜单的一个数字选项(kimi 1-4 / claude 1-3),供前端渲染
/// 快捷回答按钮 —— 用户在卡片上点击 = 把 key 写回 TUI 完成选择。
/// 设计原则(2026-08-17 用户明确):chat 必须能操作 TUI 里的一切
/// (远程 channel 场景没有 tab 可聚焦);LLM 不擅自代办,但用户本人
/// 的决策不能被迫离开 chat。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MenuOption {
    pub key: String,
    pub label: String,
}

/// 菜单解析结果(waiting 指纹用,2026-09-29 P0):问题行、预览内容行、
/// 选项列表三段分字段存放(clippy type_complexity 拆型)。
/// 复审第二轮 #7:预览行是 (截断前完整字符数, 截断后内容) —— 两条
/// 不同长命令共享前 120 字符时靠全长区分,防撞指纹吞等待。
struct MenuParse {
    prompt: String,
    prelude: Vec<(usize, String)>,
    options: Vec<MenuOption>,
}

/// 当前**活动对话框**观察(Task 2,2026-11-23 spec):帧内区域 + 区域
/// 内拼接正文,供 waiting 指纹 / 菜单解析消费。纯进程内 —— **不新增
/// 公开 raw-text IPC**;正文只经 crate 内访问,不进 wire/日志/审计。
pub struct DialogObservation {
    pub region: ScreenRegion,
    /// 区域内正文(逐行拼接);私有,crate 内消费。
    text: String,
}

impl DialogObservation {
    /// 对话框区域内正文(进程内消费;不进 IPC/日志/审计)。
    pub(crate) fn text(&self) -> &str {
        &self.text
    }
}

/// 帧内区域的正文拼接(仅进程内)。
fn region_text(frame: &ScreenFrame, region: ScreenRegion) -> String {
    frame
        .text
        .lines()
        .enumerate()
        .filter(|(i, _)| region.contains(*i as u16))
        .map(|(_, line)| line)
        .collect::<Vec<_>>()
        .join("\n")
}

/// agent TUI 状态栏解析结果(2026-09-20,AgentsSidebar 卡片状态行):
/// 每段独立可选 —— 拿不到就不显示哪段,不硬凑。wire 上 None 段不
/// 序列化(各字段 skip_serializing_if),前端按 key 缺省跳过。
/// permission 是规范化小写原文("never ask" / "ask when needed" /
/// "manual"(kimi 2.x manual 模式无 badge 的兜底)/ "accept edits"…),
/// 展示层负责 i18n 映射,未知值原样显示。
/// 2026-10-15 补 Deserialize 派生:跨机协同 peer 帧
/// (remote/peer_protocol.rs::PeerAgentEvent.status)需要 round-trip 解码;
/// 纯增量派生,wire 形状不变(Option 字段缺省反序列化为 None)。
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AgentUiStatus {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_pct: Option<u32>,
    /// context 明细串(如 `132k/1M`),与 pct 同一来源行。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_detail: Option<String>,
}

impl AgentUiStatus {
    /// 四段全空 = 无信息(不缓存、不发事件、不进快照)。
    pub fn is_empty(&self) -> bool {
        self.model.is_none()
            && self.thinking.is_none()
            && self.permission.is_none()
            && self.context_pct.is_none()
            && self.context_detail.is_none()
    }
}

/// busy→idle 判定阈值:快照尾部连续相同轮数(2s/轮;画面变化当轮记
/// unchanged=0,第 5 轮相同即 unchanged=4 ≈ 10 秒画面稳定时触发)。
const IDLE_THRESHOLD: u32 = 4;

/// 纯装饰行判定(2026-09-01,idle_excerpt 用):整行只由制表框线字符与
/// 空白组成(TUI 输入框的顶/底边、分隔线等),不含任何实质内容。
fn is_chrome_line(line: &str) -> bool {
    !line.is_empty() && line.chars().all(is_chrome_char)
}

/// 结构对话框证据只扫当前可见帧**底部窗口**的这段行数(不读 scrollback)。
const STRUCTURAL_DIALOG_WINDOW: u16 = 12;
/// 选项块上方最多向上找几行,寻找含 `?` / `？` 的问题行。
const STRUCTURAL_QUESTION_SCAN: u16 = 4;

/// 纯结构判定(review I2):`band_end` 之上是正文区,只看底部窗口里
/// 是否出现「问题行 + 从 1 开始的连续编号选项块(≥2 条)」。与 catalog
/// 正则完全无关;任何一条不满足都返回 false(调用方保持 Unknown)。
fn structural_dialog_window(lines: &[&str], band_end: u16) -> bool {
    let n = lines.len() as u16;
    if n == 0 {
        return false;
    }
    let end = band_end.min(n);
    if end == 0 {
        return false;
    }
    let start = end.saturating_sub(STRUCTURAL_DIALOG_WINDOW);
    let mut row = start;
    while row < end {
        let mut cursor = row;
        let mut expect = 1u32;
        while cursor < end {
            match parse_option_line(lines[cursor as usize]) {
                Some((number, _)) if number == expect => {
                    expect += 1;
                    cursor += 1;
                }
                _ => break,
            }
        }
        // expect == 1 表示没有选项;>= 3 表示已收下编号 1、2 至少两条。
        if expect > 2 && question_within_scan(lines, row, start) {
            return true;
        }
        row = if cursor > row { cursor } else { row + 1 };
    }
    false
}

/// 选项块上方(≤ [`STRUCTURAL_QUESTION_SCAN`] 行、允许空行 / 框线)是否
/// 存在含问号的实质行。
fn question_within_scan(lines: &[&str], options_start: u16, window_start: u16) -> bool {
    let floor = window_start.max(options_start.saturating_sub(STRUCTURAL_QUESTION_SCAN));
    for row in (floor..options_start).rev() {
        let line = lines[row as usize];
        if line.trim().is_empty() || is_chrome_line(line) {
            continue;
        }
        if line.contains('?') || line.contains('？') {
            return true;
        }
    }
    false
}

/// 单个制表框线 / 装饰字符(2026-11-23 Task 3):输入区「提示符后的正文」
/// 判定要剥掉这些字符 —— 底边锚(`╹▀…`)命中后行尾剩下的框线 glyph
/// 不算用户输入。
fn is_chrome_char(c: char) -> bool {
    c.is_whitespace() || "╭╮╰╯─│┃┌┐└┘├┤┬┴┼═║╔╗╚╝╹▀▄▁▔".contains(c)
}

/// spinner 帧字符判定(2026-09-29,静默协议 P0):waiting 指纹兜底规范化
/// 时剔除 —— 各 CLI 的忙碌/等待动画帧(braille ⠋⠙…、月相 🌑…🌘、
/// 扇形 ◐◓◑◒ / ◴◷◶◵ / ◜◝◞◟◠◡)每轮旋转都改写尾帧,不剔除会把
/// 「同一张确认卡挂着」误判成「新的等待」反复重发。
fn is_spinner_frame_char(c: char) -> bool {
    matches!(c,
        '\u{2800}'..='\u{28FF}' // braille patterns(⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏ …)
        | '\u{1F311}'..='\u{1F318}' // 月相(🌑🌒🌓🌔🌕🌖🌗🌘)
        | '\u{25D0}'..='\u{25D3}' // ◐◑◒◓
        | '\u{25F4}'..='\u{25F7}' // ◴◵◶◷
        | '\u{25DC}'..='\u{25E1}' // ◜◝◞◟◠◡
    )
}

/// 前台识别翻 None 的退出去抖轮数(2026-08-21 review R1):连续 ≥2 轮
/// 识别不到白名单前台 agent 才发 AgentExited。ps 单轮瞬时失败会让
/// 所有 tab 一起翻 None,单轮即发 = 全 tab 误报退出 + 前端解绑;
/// 真实退出最多延迟 2 轮 × 2s ≈ 4s 才被感知,可接受(以「去抖 4 秒」
/// 换「不因瞬时故障炸一堆假 Exited」)。
const FG_EXIT_DEBOUNCE_ROUNDS: u32 = 2;

#[derive(Default)]
struct Stability {
    last_observed_at: Option<std::time::Instant>,
    agent_id: Option<String>,
    instance_generation: Option<String>,
    tail_hash: u64,
    unchanged: u32,
    /// 上次 hash 变化以来还没报过 idle。
    idle_armed: bool,
    /// 已报过 idle 且尚未报 busy —— 画面再变时迁移为 Busy(只发一次)。
    idle_reported: bool,
    /// 上轮观察到的 resize 代际(2026-09-17,E19):None = 首轮观察
    /// (基线轮不算 resize,保持「首轮 hash 变化即视为一次活动」的
    /// 既有语义 —— 否则在 watcher 首轮之前 resize 过的 tab 永远无法
    /// arm idle 检测)。
    last_resize_gen: Option<u64>,
}

/// `   ▶ 1. Approve once` → (1, "Approve once");`2)` 变体也收。
/// 选中行前缀符号按实测收集:kimi 用 `▶`,codex 用 `›`(U+203A,
/// 2026-09-08 实测审批弹窗,选中行 `› 1. Yes, proceed (y)`)。`❯`
/// (U+276F)也一并剥掉 —— 与 claude-code 输入行同形,防使用该符号的
/// 菜单因编号序列从 2 开始、严格递增校验直接判空。`→`(U+2192)是
/// kimi-code AskUserQuestion 问答面板的选中行标记(2026-09-19 实测,
/// `→ [1] …`);该面板的编号是 `[N] label` 形态,与 `N. label` 并列支持。
/// 手写前缀解析(每事件一次的低频路径,不为它再编 regex)。
/// label 截 60 字符防御超长行。
fn parse_option_line(line: &str) -> Option<(u32, String)> {
    let t = line.trim_start();
    let t = t
        .strip_prefix('▶')
        .or_else(|| t.strip_prefix('❯'))
        .or_else(|| t.strip_prefix('›'))
        .or_else(|| t.strip_prefix('→'))
        .map_or(t, |s| s.trim_start());
    let (digits, rest) = if let Some(bracketed) = t.strip_prefix('[') {
        // `[N] label`(kimi-code 问答面板)
        let digit_end = bracketed
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(bracketed.len());
        let (digits, rest) = bracketed.split_at(digit_end);
        (digits, rest.strip_prefix(']')?)
    } else {
        // `N. label` / `N) label`(审批菜单)
        let digit_end = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
        let (digits, rest) = t.split_at(digit_end);
        (
            digits,
            rest.strip_prefix('.').or_else(|| rest.strip_prefix(')'))?,
        )
    };
    // 只收个位数编号:菜单 1-9;两位以上多半是别的列表,且写回键
    // 约束为单字符,收了也答不了。
    if digits.len() != 1 {
        return None;
    }
    let label = rest.trim();
    if label.is_empty() {
        return None;
    }
    Some((digits.parse().ok()?, label.chars().take(60).collect()))
}

/// per-tab 状态:None=Idle,Some(指纹)=Waiting。
/// 指纹不是 excerpt 原文(2026-09-29,静默协议 P0,spec §1.3):
/// 「菜单解析结果优先」—— 解析到选项列表时指纹 = 问题行 + 预览内容行
/// (命令预览,复审 #2 补入)+ 选项列表(对旋转 Tip / spinner 帧等尾帧
/// 微变免疫);解析不到时退回规范化 excerpt(剔除 `Tip:` 行与 spinner
/// 帧字符)。指纹内容变化 = 新的等待;事件携带的 excerpt 仍是实时原文
/// (展示信息不丢)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SafetyObservationState {
    Busy,
    Waiting,
    Resolved,
}

/// Kimi Code 权限 badge(行首固定显示名;与 catalog 的 permission 正则同集)。
const KIMI_PERMISSION_BADGES: &[&str] = &[
    "never ask",
    "ask when needed",
    "auto",
    "yolo",
    "plan",
    "swarm",
    "tower",
];

/// Kimi 权限 badge 的**精确**行首匹配(catalog 前缀
/// `^[ \t]*\[?[ \t]*(badge)[ \t]*\]?[ \t]+`)。
///
/// 返回 badge 组之后的字节下标(已消费至少一个分隔空白);不是合法 badge
/// 行 → None。不能用 `starts_with(badge)`:那会把 `automatic` /
/// `planning` / `towering` 当成 `auto` / `plan` / `tower` 的权限行
/// (2026-11-17 review agent-6)。
fn kimi_permission_badge_end(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let skip_spaces = |at: &mut usize| {
        while *at < bytes.len() && (bytes[*at] == b' ' || bytes[*at] == b'\t') {
            *at += 1;
        }
    };
    let mut at = 0;
    skip_spaces(&mut at);
    if at < bytes.len() && bytes[at] == b'[' {
        at += 1;
        skip_spaces(&mut at);
    }
    let badge = KIMI_PERMISSION_BADGES.iter().find(|badge| {
        line[at..]
            .get(..badge.len())
            .is_some_and(|candidate| candidate.eq_ignore_ascii_case(badge))
    })?;
    at += badge.len();
    // catalog 前缀:`[ \t]*\]?[ \t]+` —— 先尝试可选 `]`,再要求至少一个空白。
    let after_badge = at;
    let mut close = at;
    skip_spaces(&mut close);
    if close < bytes.len() && bytes[close] == b']' {
        let mut after_close = close + 1;
        let before = after_close;
        skip_spaces(&mut after_close);
        if after_close == before {
            return None;
        }
        return Some(after_close);
    }
    // 没有 `]`:badge 后必须紧跟至少一个空白(不能是更长单词的前缀)。
    let mut after_spaces = after_badge;
    let before = after_spaces;
    skip_spaces(&mut after_spaces);
    if after_spaces == before {
        return None;
    }
    Some(after_spaces)
}

/// badge 之后的余量是否**以 thinking 槽开头**(没有真实模型 token)。
/// 镜像 catalog model / permission 收尾里的 thinking 槽形态,一个不收多:
/// - 精确 `thinking:` 槽:`:…`(compact)、`:[ \t]*[A-Za-z0-9_]+`(档位)、
///   `[ \t]{2}\S`(双空格截断);
/// - 字母级联截断:`t…` / `th…` / … / `thinkin…`(省略号**紧跟**级联,
///   与 catalog 一致,不容空白)。
fn kimi_remainder_starts_with_thinking_slot(rest: &str) -> bool {
    let t = rest.trim_start_matches([' ', '\t']);
    if let Some(after) = t.strip_prefix("thinking:") {
        let trimmed = after.trim_start_matches([' ', '\t']);
        // `:…` / `: …`(冒号 + 空白 + 省略号,正是归一化的输入形态)。
        if trimmed.starts_with('…') {
            return true;
        }
        // `:[ \t]*[A-Za-z0-9_]+`(档位槽)。
        if !trimmed.is_empty()
            && trimmed.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        {
            return true;
        }
        // `[ \t]{2}\S`(双空格截断槽)。
        let skipped = after.len() - trimmed.len();
        return skipped >= 2 && !trimmed.is_empty();
    }
    let mut at = 0usize;
    for (next_at, expected) in ["t", "h", "i", "n", "k", "i", "n"].into_iter().enumerate() {
        if !t[at..].starts_with(expected) {
            break;
        }
        at = next_at + 1;
        if t[at..].starts_with('…') {
            return true;
        }
    }
    false
}

/// 「精确 badge + thinking 槽、但 badge 与槽之间**没有真实模型 token**」
/// 的 Kimi footer 行(台账 252:窄终端把模型段整个截掉,只剩
/// `auto thinking: …` 这类形态)。
///
/// 这种行不得参与 model / permission / thinking 匹配:归一化会把
/// `thinking: …` 收成 `thinking:…`,随后 model 正则的 badge 可选组会把
/// badge 本身误读成模型(`auto thinking:…` → model="auto"),再触发
/// 「permission 正则配了但没命中、而 model 命中 → 补 manual」的回落 —
/// 产出 `model=auto / permission=manual` 的整行假证据。真实 footer 的
/// badge 与 thinking 槽之间必有模型 token(`provider (model)` 这类,
/// 含大小写 / 括号线段),不受影响;goal 槽(`[goal …]`)与 Context 行
/// 也不经过这条守卫。
fn kimi_badge_line_missing_model(line: &str) -> bool {
    let Some(badge_end) = kimi_permission_badge_end(line) else {
        return false;
    };
    kimi_remainder_starts_with_thinking_slot(&line[badge_end..])
}

/// Kimi Code 2.6.1 窄终端 footer 的截断归一化。
///
/// 实测(run ade22e6ef4bf,52 列):选中 `Ask When Needed` 后 footer 变成
/// ` Ask When Needed  isolated mock (live-a) thinking: …` —— 档位槽被截成
/// 「冒号 + 空格 + U+2026」。编译期正则只认 `thinking:…`(冒号紧跟省略号),
/// 于是 model / permission 两段整行失配 → 运行时 Permission 核验永远读不到
/// 生效证据(`permission_verify_unreadable`)。
///
/// 这里只归一化**精确 badge 行首**的 footer 行:把 `thinking:<空白>…`
/// 收成 `thinking:…`,让既有 model / permission 收尾命中。档位本身仍不在
/// 屏上 → thinking 保持 None(不猜)。三个边界:
/// - badge 后必须是与 catalog 一致的精确分隔(空白 / 合法 `]` 形态),
///   `automatic` / `planning` / `towering` 等更长单词不匹配;
/// - 省略号必须是该行**最后的非空白内容** —— 拒绝
///   `thinking: … because …` 这类带尾随正文的形似行文;
/// - 定位**最后一个**合法 `thinking:` 槽:模型括号里的同名字符串不抢先。
/// transcript prose(`Still thinking: …`)不以 badge 开头,不受影响。
fn normalize_kimi_truncated_thinking(tail: &str) -> Cow<'_, str> {
    if !tail.contains("thinking:") || !tail.contains('…') {
        return Cow::Borrowed(tail);
    }
    let mut changed = false;
    let lines: Vec<Cow<'_, str>> = tail
        .lines()
        .map(|line| {
            let Some(badge_end) = kimi_permission_badge_end(line) else {
                return Cow::Borrowed(line);
            };
            let rest = &line[badge_end..];
            let Some(rel) = rest.rmatch_indices("thinking:").find_map(|(rel, _)| {
                let at = badge_end + rel;
                let preceded_by_space = line[..at]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c == ' ' || c == '\t');
                if !preceded_by_space {
                    return None;
                }
                let after_colon = &line[at + "thinking:".len()..];
                let after_spaces = after_colon.trim_start_matches([' ', '\t']);
                if !after_spaces.starts_with('…') || after_spaces.len() == after_colon.len() {
                    return None;
                }
                if !after_spaces['…'.len_utf8()..].trim().is_empty() {
                    return None;
                }
                Some(rel)
            }) else {
                return Cow::Borrowed(line);
            };
            let at = badge_end + rel;
            let after_colon = &line[at + "thinking:".len()..];
            let after_spaces = after_colon.trim_start_matches([' ', '\t']);
            changed = true;
            let mut out = String::with_capacity(line.len());
            out.push_str(&line[..at + "thinking:".len()]);
            out.push('…');
            out.push_str(&after_spaces['…'.len_utf8()..]);
            Cow::Owned(out)
        })
        .collect();
    if changed {
        Cow::Owned(
            lines
                .into_iter()
                .map(Cow::into_owned)
                .collect::<Vec<_>>()
                .join("\n"),
        )
    } else {
        Cow::Borrowed(tail)
    }
}

// ── 有界 pattern health(Task 5,2026-11-23 spec §8.3)─────────────────────
//
// 按 tab / agent / category 记录 catalog 正则的近期表现:**只存结构元数据**
// (命中时刻、连续未命中轮数、帧尺寸、固定原因短码),绝不保存屏幕正文、
// pattern 原文或版本推断。失配只说明「可能漂移」,不能证明当前 CLI 版本
// 不支持 —— 因此诊断里没有 unsupported 一类结论。
//
// 偶发命中即证明该类别正则仍能工作;只有「静止画面 + 前台 Agent +
// 连续零命中」持续既有窗口(沿用旧 PatternMissTracker 的 60s = 30 轮)
// 才升为 `suspected_drift`,同一 streak 再翻一个窗口才 `degraded`。
// 画面变化(busy spinner / 输出滚动)与 resize 都会清零当轮 streak,
// 正常 waiting→idle 由 idle 命中解释,不会给 Waiting 记漂移。

/// 健康表全局条目上限(按 tab × category 计):每 tab 固定 4 类,
/// 因此最多保留 256 个 tab 的完整健康表;超出时淘汰最久未更新的 tab。
pub const PATTERN_HEALTH_MAX_ENTRIES: usize = 1024;
/// 全局最多保留的 tab 数(条目上限 / 每 tab 类别数)。
pub const PATTERN_HEALTH_MAX_TABS: usize = PATTERN_HEALTH_MAX_ENTRIES / PATTERN_CATEGORY_COUNT;
/// 读屏 watcher 的轮询节奏(单一来源):Tauri watcher 的 interval 与失配
/// 窗口共同引用本常量,避免 60s/2s 在两处各自硬编码后漂移。
pub const OBSERVATION_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
/// 稳定零命中判定窗口:沿用旧 PatternMissTracker 的 60s(2s/轮),不引入
/// 新的时间契约。`degraded` = 同一 streak 再走一个窗口(2 × 本值)。
pub const PATTERN_HEALTH_MISS_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);
/// 阈值轮数由窗口 / 轮询间隔派生(60s / 2s = 30 轮),不与任一侧耦合。
pub const PATTERN_HEALTH_MISS_ROUNDS: u32 =
    (PATTERN_HEALTH_MISS_WINDOW.as_secs() / OBSERVATION_POLL_INTERVAL.as_secs()) as u32;

/// 一次失配上报(glue 层写日志的字段来源)。**不含** tab 自由文本、
/// 屏幕正文或 pattern 原文 —— 只有身份、类别、计数、尺寸与固定原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternHealthReport {
    pub tab_id: String,
    pub agent_id: String,
    pub category: PatternCategory,
    pub misses: u32,
    pub rows: u16,
    pub cols: u16,
    pub reason_code: PatternHealthReason,
}

/// 一轮 poll 已判定好的类别命中 / 结构性证据(poll 内部构造)。
#[derive(Debug, Clone, Copy, Default)]
pub struct PatternRoundFacts {
    /// 当前活动对话框(交互 pattern 锚定 + 当前性)在屏。
    pub dialog_present: bool,
    /// **独立结构证据**(不依赖 interaction_patterns):当前帧底部窗口内
    /// 存在「问题行 + 合法编号选项块」且输入锚不在场,见
    /// [`InteractionWatcher::structural_dialog_present`]。
    pub structural_dialog: bool,
    pub waiting_hit: bool,
    pub idle_hit: bool,
    /// 同一帧的输入区状态(与 `IdleCandidate` / Idle 事件同一口径):
    /// 只有 `Empty` 才算「idle 已被证明」;缺省 = Unknown(不证明)。
    pub input_state: InputState,
    pub busy_hit: bool,
    /// 至少一个状态字段解析成功(Status 类别只有命中证据:状态栏是否
    /// 「应该」在屏随 Agent 而异,缺席不构成漂移证据)。
    pub status_parsed: bool,
}

#[derive(Debug, Clone, Default)]
struct CategoryHealth {
    /// 本代际内是否命中过(证明该类别正则能工作)。
    matched: bool,
    misses: u32,
    /// 当前 streak 已上报(阈值只报一次,防每轮刷屏)。
    reported: bool,
    last_match_ms: Option<u64>,
    rows: u16,
    cols: u16,
    reason_code: Option<PatternHealthReason>,
}

#[derive(Debug)]
struct TabHealth {
    agent_id: String,
    generation: Option<String>,
    /// 上一轮帧正文 hash(含空行、不含光标):静止判据。
    last_text_hash: Option<u64>,
    last_resize_generation: u64,
    /// 最近一次更新的单调序号(LRU 淘汰用)。
    touch: u64,
    categories: [CategoryHealth; PATTERN_CATEGORY_COUNT],
}

impl TabHealth {
    fn new(agent_id: String, generation: Option<String>, touch: u64) -> Self {
        Self {
            agent_id,
            generation,
            last_text_hash: None,
            last_resize_generation: 0,
            touch,
            categories: Default::default(),
        }
    }
}

/// 有界 pattern health 表(纯内存,不上盘、不上 wire 正文)。
///
/// 由 `InteractionWatcher::poll` 每轮驱动:**未判定轮**(无前台识别 /
/// 空帧)既不计也不清;真实 `AgentExited`、tab 消失与「agent / 实例代号
/// 变化」才清旧计数(换代重置后从基线重新累计);帧变化或 resize 清零
/// 当轮 streak(不计数)。
#[derive(Debug)]
pub struct PatternHealthTracker {
    tabs: HashMap<String, TabHealth>,
    reports: Vec<PatternHealthReport>,
    touch_seq: u64,
    miss_rounds: u32,
}

impl Default for PatternHealthTracker {
    fn default() -> Self {
        Self {
            tabs: HashMap::new(),
            reports: Vec::new(),
            touch_seq: 0,
            miss_rounds: PATTERN_HEALTH_MISS_ROUNDS,
        }
    }
}

fn frame_text_hash(text: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(text, &mut h);
    std::hash::Hasher::finish(&h)
}

/// 记一次类别未命中;返回 Some(misses) 表示本轮首次达到阈值、需要上报。
fn record_category_miss(
    entry: &mut CategoryHealth,
    reason: PatternHealthReason,
    miss_rounds: u32,
) -> Option<u32> {
    entry.misses = entry.misses.saturating_add(1);
    entry.reason_code = Some(reason);
    if entry.misses >= miss_rounds && !entry.reported {
        entry.reported = true;
        Some(entry.misses)
    } else {
        None
    }
}

impl PatternHealthTracker {
    /// 一轮更新(纯逻辑;不取锁、不做 IO、不读时钟 —— `now_ms` 由调用方给)。
    pub fn update(
        &mut self,
        tab_id: &str,
        agent_id: &str,
        generation: Option<&str>,
        frame: &ScreenFrame,
        facts: PatternRoundFacts,
        now_ms: u64,
    ) {
        let rows = frame.rows;
        let cols = frame.cols;
        let hash = frame_text_hash(&frame.text);
        let resize = frame.resize_generation;
        self.touch_seq = self.touch_seq.saturating_add(1);
        let touch = self.touch_seq;
        if let Some(existing) = self.tabs.get_mut(tab_id) {
            existing.touch = touch;
        } else {
            if self.tabs.len() >= PATTERN_HEALTH_MAX_TABS {
                if let Some(victim) = self
                    .tabs
                    .iter()
                    .min_by_key(|(_, tab)| tab.touch)
                    .map(|(tab, _)| tab.clone())
                {
                    self.tabs.remove(&victim);
                }
            }
            self.tabs.insert(
                tab_id.to_owned(),
                TabHealth::new(agent_id.to_owned(), generation.map(str::to_owned), touch),
            );
        }
        let Some(tab) = self.tabs.get_mut(tab_id) else {
            return;
        };
        // 换代 / 换前台 Agent:旧计数对新实例无意义,整表重置并从基线开始。
        let identity_changed = tab.agent_id != agent_id || tab.generation.as_deref() != generation;
        if identity_changed {
            tab.agent_id = agent_id.to_owned();
            tab.generation = generation.map(str::to_owned);
            tab.categories = Default::default();
            tab.last_text_hash = Some(hash);
            tab.last_resize_generation = resize;
        }
        // 帧尺寸是当前布局元数据:每类都随本轮刷新(即使该类尚未判定或
        // 刚从换代重置),让「未知」也带着当轮尺寸,而不是伪造 0×0。
        for category in &mut tab.categories {
            category.rows = rows;
            category.cols = cols;
        }
        if identity_changed {
            return;
        }
        let baseline = tab.last_text_hash.is_none();
        // 基线轮与旧 PatternMissTracker 同口径:没有变化证据即按静止计入
        // (阈值窗口 = 60s 的契约逐字保留)。
        let static_frame =
            baseline || (tab.last_text_hash == Some(hash) && tab.last_resize_generation == resize);
        tab.last_text_hash = Some(hash);
        tab.last_resize_generation = resize;
        // 非静止轮(画面变化 / resize):不计数、清零 streak —— 「连续」
        // 静止才有资格进入漂移判定;正常 busy spinner 永远走这条。
        if !static_frame {
            for category in &mut tab.categories {
                category.misses = 0;
                category.reported = false;
                category.reason_code = None;
            }
        }
        // 命中即证明该类别正则仍能工作:清零 streak、记录命中时刻。
        // Idle 的「命中」自 2026-11-26 起要求同一帧输入区 **Empty** —— 只有
        // 正则命中而输入区非空 / 未知时不能算证明(idle 实际不会发出)。
        let idle_verified = facts.idle_hit && facts.input_state == InputState::Empty;
        let hits = [
            (PatternCategory::Waiting, facts.waiting_hit),
            (PatternCategory::Idle, idle_verified),
            (PatternCategory::Busy, facts.busy_hit),
            (PatternCategory::Status, facts.status_parsed),
        ];
        for (category, hit) in hits {
            if hit {
                let entry = &mut tab.categories[category.index()];
                entry.matched = true;
                entry.misses = 0;
                entry.reported = false;
                entry.last_match_ms = Some(now_ms);
                entry.reason_code = None;
            }
        }
        if !static_frame {
            return;
        }
        // 按类别独立判定(review I1/I2):**status / busy 命中不是 waiting /
        // idle 失配的解释项**,不能被拿去掩盖正则漂移。
        //
        // - Waiting:独立结构证据(问题行 + 合法编号选项块)在屏,但
        //   interaction_patterns 不识别它 —— 这正是「等待正则失效」的可疑
        //   信号;普通空闲 / busy 画面没有这种结构,不会误报。
        // - Idle:沿用旧 PatternMissTracker 的 `waiting||idle` 命中闸
        //   (只归因到 Idle 一侧)。有活动对话框(结构或 pattern)时空闲
        //   缺席是正常语义,不计数;静止画面变化 / resize 已在上面清零,
        //   正常 busy spinner 永远走那条。状态栏解析成功也**不能**解释掉
        //   idle 失配。
        //   **2026-11-26 review**:idle 正则命中但输入区归属不明时,Idle
        //   不会发出,按固定短码计入 Idle streak。可见草稿是输入区的正确否决,
        //   不是正则漂移:只保留固定原因与 Unknown,不累计 streak;画面一有
        //   真实变化仍会重置该原因。
        // - Busy:缺席是正常现象(空闲屏 / 流式输出都不要求 busy 指示),
        //   恒不因缺席记漂移。
        let mut pending: Vec<(PatternCategory, u32, PatternHealthReason)> = Vec::new();
        if facts.structural_dialog && !facts.waiting_hit {
            let reason = PatternHealthReason::DialogWithoutPattern;
            if let Some(misses) = record_category_miss(
                &mut tab.categories[PatternCategory::Waiting.index()],
                reason,
                self.miss_rounds,
            ) {
                pending.push((PatternCategory::Waiting, misses, reason));
            }
        }
        let idle_reason = if !facts.dialog_present && !facts.structural_dialog {
            match (facts.idle_hit, facts.input_state) {
                (true, InputState::NonEmpty) => {
                    let entry = &mut tab.categories[PatternCategory::Idle.index()];
                    entry.misses = 0;
                    entry.reported = false;
                    entry.matched = false;
                    entry.reason_code = Some(PatternHealthReason::IdleInputNotEmpty);
                    None
                }
                (true, InputState::Unknown) => Some(PatternHealthReason::IdleInputUnconfirmed),
                (true, InputState::Empty) => None,
                (false, _) if !facts.waiting_hit => Some(PatternHealthReason::StaticUnattributed),
                (false, _) => None,
            }
        } else {
            None
        };
        if let Some(reason) = idle_reason {
            if let Some(misses) = record_category_miss(
                &mut tab.categories[PatternCategory::Idle.index()],
                reason,
                self.miss_rounds,
            ) {
                pending.push((PatternCategory::Idle, misses, reason));
            }
        }
        let agent_id = tab.agent_id.clone();
        for (category, misses, reason_code) in pending {
            self.reports.push(PatternHealthReport {
                tab_id: tab_id.to_owned(),
                agent_id: agent_id.clone(),
                category,
                misses,
                rows,
                cols,
                reason_code,
            });
        }
    }

    fn state_of(&self, entry: &CategoryHealth) -> PatternHealthState {
        if entry.misses >= self.miss_rounds.saturating_mul(2) {
            PatternHealthState::Degraded
        } else if entry.misses >= self.miss_rounds {
            PatternHealthState::SuspectedDrift
        } else if entry.matched {
            PatternHealthState::Healthy
        } else {
            PatternHealthState::Unknown
        }
    }

    /// 当前 tab 的健康快照(固定 4 类,顺序 = [`PatternCategory::ALL`])。
    pub fn snapshots(&self, tab_id: &str) -> Vec<PatternHealthSnapshot> {
        let Some(tab) = self.tabs.get(tab_id) else {
            return Vec::new();
        };
        PatternCategory::ALL
            .iter()
            .map(|&category| {
                let entry = &tab.categories[category.index()];
                PatternHealthSnapshot {
                    agent_id: tab.agent_id.clone(),
                    category,
                    state: self.state_of(entry),
                    last_match_ms: entry.last_match_ms,
                    consecutive_misses: entry.misses,
                    rows: entry.rows,
                    cols: entry.cols,
                    reason_code: entry.reason_code,
                }
            })
            .collect()
    }

    /// 取走本轮累计的失配上报(glue 层写零正文日志)。
    pub fn take_reports(&mut self) -> Vec<PatternHealthReport> {
        std::mem::take(&mut self.reports)
    }

    /// tab 关闭 / 无前台 Agent / 识别不确定:清条目(重建从零开始)。
    /// 真实退出 / 条目消失时清理该 tab 的健康计数。
    ///
    /// **不是**「未判定轮」的清零点：无前台识别或空帧的轮次不得调用本方法
    /// （那会丢掉已累计的 streak，洗掉真实漂移证据）。换 agent / 实例代号
    /// 由 `update` 的身份闸整表重置，tab 消失由 `retain_tabs` 清理。
    pub fn remove_tab(&mut self, tab_id: &str) {
        self.tabs.remove(tab_id);
    }

    /// 本轮未观察到的 tab 一并清理(无界堆积防线)。
    pub fn retain_tabs(&mut self, observed: &std::collections::HashSet<&str>) {
        self.tabs
            .retain(|tab_id, _| observed.contains(tab_id.as_str()));
    }

    /// 当前保存的 tab 数(边界测试用)。
    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }
}

fn system_time_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

pub struct InteractionWatcher {
    /// (agent_id, 编译后的 patterns);只收 collaborative 且 patterns 非空的。
    matchers: Vec<(String, Vec<Regex>)>,
    /// (agent_id, 编译后的 idle_patterns);空表 agent 不收。
    idle_matchers: Vec<(String, Vec<Regex>)>,
    /// (agent_id, 编译后的 busy_patterns,2026-09-01):idle 判定的否决项
    /// —— 画面尾部命中即视为「仍在工作」,静止 + idle 命中也不报 Idle。
    busy_matchers: Vec<(String, Vec<Regex>)>,
    states: HashMap<String, Option<String>>,
    stability: HashMap<String, Stability>,
    safety_activity: HashMap<String, (String, Option<String>, SafetyObservationState)>,
    /// per-tab 上一轮识别到的前台白名单 agent(2026-08-21,appeared/exited
    /// 迁移检测用)。tab 首轮观察只写基线不发事件;tab 消失时随清理路径
    /// 一并移除(不发 Exited,理由见 poll 尾部注释)。
    foreground_agents: HashMap<String, String>,
    /// per-tab 最近一轮的结构化屏幕观察(Task 3,2026-11-23 spec):
    /// 只读证据(activity + input_state + 帧身份,无 raw 正文),
    /// `screen_activity(tab_id)` 的读取源。fg_unknown 轮 / tab 消失
    /// 时清除 —— 不确定身份的画面不得继续当当前证据。
    screen_observations: HashMap<String, ScreenObservation>,
    /// 已建立基线的 tab(首轮观察不发 Appeared,防 app 启动刷屏)。
    fg_baselined: std::collections::HashSet<String>,
    /// per-tab 连续「识别不到前台 agent(None)」轮数(2026-08-21 review
    /// R1 去抖):Some(cur) 到达时清零;连续 ≥FG_EXIT_DEBOUNCE_ROUNDS 轮
    /// None 才发 AgentExited 并清计数;去抖期间 foreground_agents 保持
    /// 原 agent 不变,恢复时直接回 Some、无中间态。tab 消失清理路径
    /// 同步移除。
    fg_missing: HashMap<String, u32>,
    /// per-tab 上轮观察到的 resize 代际(waiting 指纹用,v2.3.3 review
    /// R1):resize 重排挂着的审批菜单会改指纹(行宽变化可改选项 label
    /// 截断 / 问题行折行),与 busy/idle 的 E19 口径对齐 —— 代际变化轮
    /// 内指纹变化不视为「新的等待」,只更新指纹。与
    /// Stability.last_resize_gen 分开存:waiting 判定先于 busy/idle
    /// 分支执行,且 Waiting 期间 stability 轨迹不维护。
    /// (2026-09-29 注:指纹本身已从 excerpt 原文升级为菜单解析结果
    /// 优先,见结构体头注释;本代际免疫逻辑保持不变。)
    waiting_resize_gen: HashMap<String, u64>,
    /// (agent_id, 编译后的 status_patterns,2026-09-20):状态栏字段
    /// 解析;无 status_patterns 的 agent 不收。
    status_matchers: Vec<(String, CompiledStatusPatterns)>,
    /// per-tab 上一轮发出的状态栏解析结果(StatusUpdate 去重):值不变
    /// 不发;前台 agent 退出/切换、tab 消失时随清理路径移除。
    last_status: HashMap<String, AgentUiStatus>,
    /// 有界 pattern health(Task 5,2026-11-23 spec §8.3):per-tab × 4 类
    /// 的近期命中 / 连续失配 / 尺寸 / 固定原因。纯结构元数据,无屏幕正文。
    pattern_health: PatternHealthTracker,
}

/// 编译后的 status_patterns(2026-09-20):每段一条正则,第一个捕获组
/// 为字段值;context 例外(组 1 = 百分比,组 2 = 明细)。
#[derive(Default)]
struct CompiledStatusPatterns {
    model: Option<Regex>,
    thinking: Option<Regex>,
    permission: Option<Regex>,
    context: Option<Regex>,
}

fn codex_full_f2_warning(line: &str) -> bool {
    line.strip_prefix("⚠ ")
        .and_then(|line| {
            line.strip_suffix(" warnings · f2 to view")
                .or_else(|| line.strip_suffix(" warning · f2 to view"))
        })
        .is_some_and(|count| {
            !count.is_empty()
                && !count.starts_with('0')
                && count.bytes().all(|byte| byte.is_ascii_digit())
        })
}

impl InteractionWatcher {
    /// 编译 catalog 里 collaborative agent 的 interaction_patterns;
    /// AGY 的 OSC 状态不依赖可配置正则。
    /// idle_patterns 也一并编译(供 busy→idle 完成感知)。
    /// 非法 regex 不致命:跳过该条并进 warnings(与 catalog agents.d
    /// 解析失败只进 warnings 同一哲学)。
    pub fn new(catalog: &Catalog) -> (Self, Vec<String>) {
        let mut matchers = Vec::new();
        let mut idle_matchers = Vec::new();
        let mut busy_matchers = Vec::new();
        let mut status_matchers = Vec::new();
        let mut warnings = Vec::new();
        for agent in catalog.agents.iter().filter(|a| a.collaborative) {
            let mut compiled = Vec::new();
            for p in &agent.interaction_patterns {
                match Regex::new(p) {
                    Ok(re) => compiled.push(re),
                    Err(e) => warnings.push(format!(
                        "{}: invalid interaction_pattern `{p}`: {e}",
                        agent.id
                    )),
                }
            }
            if !compiled.is_empty() {
                matchers.push((agent.id.clone(), compiled));
            }
            let mut idle_compiled = Vec::new();
            for p in &agent.idle_patterns {
                match Regex::new(p) {
                    Ok(re) => idle_compiled.push(re),
                    Err(e) => {
                        warnings.push(format!("{}: invalid idle_pattern `{p}`: {e}", agent.id))
                    }
                }
            }
            if !idle_compiled.is_empty() {
                idle_matchers.push((agent.id.clone(), idle_compiled));
            }
            let mut busy_compiled = Vec::new();
            for p in &agent.busy_patterns {
                match Regex::new(p) {
                    Ok(re) => busy_compiled.push(re),
                    Err(e) => {
                        warnings.push(format!("{}: invalid busy_pattern `{p}`: {e}", agent.id))
                    }
                }
            }
            if !busy_compiled.is_empty() {
                busy_matchers.push((agent.id.clone(), busy_compiled));
            }
            // status_patterns(2026-09-20):四条字段正则各编各的,非法
            // 单条只丢该字段(进 warnings),不拖垮其余段。
            if let Some(sp) = &agent.status_patterns {
                let mut compile = |field: &str, pat: &Option<String>| match pat {
                    Some(p) => match Regex::new(p) {
                        Ok(re) => Some(re),
                        Err(e) => {
                            warnings.push(format!(
                                "{}: invalid status_pattern {field} `{p}`: {e}",
                                agent.id
                            ));
                            None
                        }
                    },
                    None => None,
                };
                let compiled = CompiledStatusPatterns {
                    model: compile("model", &sp.model),
                    thinking: compile("thinking", &sp.thinking),
                    permission: compile("permission", &sp.permission),
                    context: compile("context", &sp.context),
                };
                if compiled.model.is_some()
                    || compiled.thinking.is_some()
                    || compiled.permission.is_some()
                    || compiled.context.is_some()
                {
                    status_matchers.push((agent.id.clone(), compiled));
                }
            }
        }
        (
            Self {
                matchers,
                idle_matchers,
                busy_matchers,
                states: HashMap::new(),
                stability: HashMap::new(),
                safety_activity: HashMap::new(),
                foreground_agents: HashMap::new(),
                screen_observations: HashMap::new(),
                fg_baselined: std::collections::HashSet::new(),
                fg_missing: HashMap::new(),
                waiting_resize_gen: HashMap::new(),
                status_matchers,
                last_status: HashMap::new(),
                pattern_health: PatternHealthTracker::default(),
            },
            warnings,
        )
    }

    /// 尾部最后 3 个非空行拼「 / 」,≤200 字符(超出时截左保右,保留最新内容)。
    fn excerpt(tail: &str) -> String {
        let lines: Vec<&str> = tail.lines().filter(|l| !l.trim().is_empty()).collect();
        let start = lines.len().saturating_sub(3);
        let joined = lines[start..].join(" / ");
        if joined.chars().count() <= 200 {
            joined
        } else {
            joined.chars().skip(joined.chars().count() - 200).collect()
        }
    }

    /// waiting 指纹(2026-09-29,静默协议 P0,spec §1.3):菜单解析结果
    /// 优先 —— 解析到选项列表时指纹 = 问题行 + 预览内容行 + 选项列表
    /// (key + label),对旋转 Tip 行 / spinner 帧 / 倒计时等尾帧微变免疫;
    /// 解析不到时退回规范化 excerpt(剔除 `Tip:` 行与 spinner 帧字符)。
    /// 事件携带的 excerpt 仍是实时原文(见 poll),指纹只用于重发去抖。
    ///
    /// 2026-09-29 复审 #2:问题行与首个选项之间的内容行(审批卡的
    /// `$ <cmd>` 命令预览等)必须参与指纹 —— 旧版指纹只有问题行+选项,
    /// 同一「Run this command?」菜单先后审批两条不同命令时指纹相同,
    /// 若两次等待在同一个 poll 窗口内直接切换(中间无 Resolved 帧),
    /// 第二次 Waiting 被去抖吞掉,agent 永久静默等待。选项之后(footer)
    /// 的行仍不进指纹(Tip / spinner 都在那里)。
    /// 2026-09-29 复审第二轮 #7:预览行进指纹时附带截断前的完整字符数
    /// —— 每条预览行截 120 字符入指纹,两条不同长命令若共享前 120
    /// 字符(宽终端上可能)会撞指纹重蹈 #2;带全长后「前 120 相同、
    /// 之后不同」仍有区分度(全长相同且前 120 相同才撞,残余风险可
    /// 忽略)。
    /// Task 2(2026-11-23 spec):指纹只消费**活动对话框区域**正文,
    /// 问题行 + 预览 + 选项的去抖规则逐字不变;assistant 行文 / 已关闭
    /// 历史对话框根本不进入指纹输入。
    fn waiting_fingerprint(&self, agent_id: &str, dialog: &DialogObservation) -> String {
        if let Some(MenuParse {
            prompt,
            prelude,
            options,
        }) = self.menu_prompt_and_options(agent_id, dialog.text())
        {
            let mut fp = prompt;
            for (full_len, l) in &prelude {
                fp.push('\u{1f}');
                fp.push_str(&full_len.to_string());
                fp.push('\u{1e}');
                fp.push_str(l);
            }
            // 预览内容块与选项块之间换分隔符,防预览行文本与「key\u{1e}label」
            // 序列撞车(预览行是原始屏幕文本,理论可含控制符)。
            fp.push('\u{1d}');
            for o in options {
                fp.push('\u{1f}');
                fp.push_str(&o.key);
                fp.push('\u{1e}');
                fp.push_str(&o.label);
            }
            return fp;
        }
        Self::normalized_excerpt(dialog.text())
    }

    /// 指纹兜底的规范化 excerpt:剔除 `Tip:` 行(旋转提示;先剥 spinner
    /// 帧字符再判定 —— 「◐ Tip: …」这种帧字符开头的 Tip 行也要剔除)
    /// 后,口径同 `excerpt()`(尾部最后 3 个非空行,≤200 字符)。
    fn normalized_excerpt(tail: &str) -> String {
        let cleaned: Vec<String> = tail
            .lines()
            .map(|l| {
                l.chars()
                    .filter(|c| !is_spinner_frame_char(*c))
                    .collect::<String>()
            })
            .filter(|l| !l.trim_start().starts_with("Tip:"))
            .collect();
        let lines: Vec<&str> = cleaned
            .iter()
            .map(|s| s.as_str())
            .filter(|l| !l.trim().is_empty())
            .collect();
        let start = lines.len().saturating_sub(3);
        let joined = lines[start..].join(" / ");
        if joined.chars().count() <= 200 {
            joined
        } else {
            joined.chars().skip(joined.chars().count() - 200).collect()
        }
    }

    /// 当前帧的**结构化区域划分**(Task 2,2026-11-23 spec):只消费
    /// **当前可见帧行**(不读 scrollback;帧行数受 ScreenGrid 尺寸约束,
    /// ≤1000 行,解析线性完成)。底部 status/input 锚点先行识别,再定
    /// 对话框边界;锚点或结构性证据不足、边界无法确立时 `dialog = None`
    /// —— 绝不退化成「整帧 = 一个对话框」。
    ///
    /// 返回的 dialog 区域**不区分活动/已关闭**(下方出现当前输入锚点 =
    /// 已关闭):busy 否决要排除已关闭对话框的旧内容,区域本身必须保留;
    /// 「当前活动」判定见 [`InteractionWatcher::active_dialog`]。
    pub fn regions(&self, agent_id: &str, frame: &ScreenFrame) -> ScreenRegions {
        let lines: Vec<&str> = frame.text.lines().collect();
        let n = lines.len() as u16;
        let input = self
            .input_anchor_row(agent_id, &lines, frame.cursor.row)
            .map(|row| ScreenRegion {
                start_row: row,
                end_row: row.saturating_add(1),
            });
        let status_bar = self.status_bar_region(agent_id, &lines);
        let dialog = self.dialog_region(agent_id, &lines, input, status_bar);
        let band_start = [
            input.map(|region| region.start_row),
            status_bar.map(|region| region.start_row),
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(n);
        ScreenRegions {
            dialog,
            input,
            status_bar,
            workspace: ScreenRegion {
                start_row: 0,
                end_row: band_start,
            },
        }
    }

    /// 当前**活动**对话框:regions().dialog 成立,且当前输入锚点不在
    /// 对话框之下(下方出现输入框 = 对话框已关闭退回 idle;问答/审批
    /// 期间输入框消失 = 活动)。assistant 行文(锚点 + 结构性证据不足)
    /// 与已关闭历史对话框一律 None。OpenCode 保守路径:只沿 catalog
    /// 文本结构判定,**无完整样式证据时绝不凭背景样式推断**焦点或
    /// 对话框。
    pub fn active_dialog(&self, agent_id: &str, frame: &ScreenFrame) -> Option<DialogObservation> {
        let regions = self.regions(agent_id, frame);
        let dialog = regions.dialog?;
        if let Some(input) = regions.input {
            if input.start_row >= dialog.end_row {
                // 当前输入锚点位于对话框区域之下 = 对话框已关闭。
                return None;
            }
        }
        Some(DialogObservation {
            region: dialog,
            text: region_text(frame, dialog),
        })
    }

    /// 当前输入锚点行:idle_patterns 命中行里**光标最近**的一行
    /// (2026-11-24 review 修复:旧的 rposition「最后一行命中」会被输入框
    /// **之下**的 footer 提示抢走锚点 —— opencode 的 `ctrl+p commands`
    /// 在底边 `╹▀` 之下,离光标更远,不是输入区)。光标活在输入框里,
    /// 「最近命中行」把锚点钉在真实输入区上;单命中 agent
    /// (kimi/claude/codex)行为不变。距离平手取行号更小者。
    /// pub(crate):registry 测试夹具(repoll 真实网格)复用同一锚点语义。
    pub(crate) fn input_anchor_row(
        &self,
        agent_id: &str,
        lines: &[&str],
        cursor_row: u16,
    ) -> Option<u16> {
        let (_, res) = self.idle_matchers.iter().find(|(id, _)| id == agent_id)?;
        let mut best: Option<(u16, u16)> = None;
        for (row, line) in lines.iter().enumerate() {
            if !res.iter().any(|re| re.is_match(line)) {
                continue;
            }
            let distance = (row as u16).abs_diff(cursor_row);
            if best.is_none_or(|(_, best_distance)| distance < best_distance) {
                best = Some((row as u16, distance));
            }
        }
        best.map(|(row, _)| row)
    }

    /// 全部 idle 命中行(升序)。测试夹具用来把光标放进真实输入区
    /// (多命中 agent 如 opencode:首个候选 = 输入框底边,光标放它
    /// 上一行 = 框内;绝不把光标放到 footer 提示行上拿 Empty ——
    /// 那是合成位置,不是真实验证,N2 记录在案)。
    pub(crate) fn idle_match_rows(&self, agent_id: &str, lines: &[&str]) -> Vec<u16> {
        let Some((_, res)) = self.idle_matchers.iter().find(|(id, _)| id == agent_id) else {
            return Vec::new();
        };
        lines
            .iter()
            .enumerate()
            .filter(|(_, line)| res.iter().any(|re| re.is_match(line)))
            .map(|(row, _)| row as u16)
            .collect()
    }

    /// 「状态行 + 底边 `╹▀`」结构锚定判定(input_state 的多行输入框
    /// 豁免用:框内状态行不算用户草稿)。`line_and_border` = 候选行与
    /// 锚点行(纯框线底边)的拼接;命中任一 status_pattern 且**匹配必须
    /// 从第 0 字节开始** —— `(?m)` 的 `^` 也认内部行首,不限制起点会
    /// 把区间深处的状态行误判成「本行是状态行」。复用 catalog 结构锚,
    /// 不新增子串启发式。
    fn status_line_anchored(&self, agent_id: &str, line_and_border: &str) -> bool {
        self.status_matchers
            .iter()
            .find(|(id, _)| id == agent_id)
            .is_some_and(|(_, sp)| {
                [&sp.model, &sp.thinking, &sp.permission, &sp.context]
                    .iter()
                    .any(|re| {
                        re.as_ref()
                            .and_then(|re| re.find(line_and_border))
                            .is_some_and(|matched| matched.start() == 0)
                    })
            })
    }

    /// 底部状态栏区域:自底向上、每行**逐行**命中任一 status_patterns
    /// 字段正则的连续行块(kimi footer = 模型行 + context 行;claude /
    /// codex = 单行)。一行都没命中时回退「最小底部窗口」(k ≤ 3,
    /// 负例锁定的边界),窗口里**允许哪些字段**取决于该 agent 的状态
    /// 模式形态:
    ///
    /// - 含**跨行结构锚**的模式串(出现 `\n[` —— 换行后紧跟字符类,即
    ///   锚定「下一行的行首形态」,如 opencode「状态行 + 底边 `╹▀`」):
    ///   全部字段进窗口。这类 agent 的状态行本就依赖两行情境,逐行
    ///   主扫描永远 miss。opencode 的形态下区域含底边行,与 input
    ///   区域**重叠**(见 ScreenRegions 文档);其消息区与输入框同属
    ///   `┃` 边框块、共享同一形状语言,消息行紧贴底边且含
    ///   `build|plan · …` 时无法与状态行区分 —— 该边界刻意接受,见
    ///   `docs/minor-issues.md`。
    /// - 单行模式(kimi / claude / codex):**只放行 context 字段**。
    ///   只有 context 明细存在真实折行(窄终端把括号滚到下一行,
    ///   既有 MINOR-5 用例锁定);model / thinking / permission 的状态形
    ///   正文行落在窗口内会被误读成状态栏(实测:`K3 thinking: high`
    ///   消息行 → model/thinking/manual,`gpt-5 · /proj` → model),
    ///   一律不得走窗口。注意判别不能只看模式串是否含 `\n`:单行
    ///   模式的否定字符类(`[^)\n]` / `[^\n·]`)同样含该转义,须锚定
    ///   `\n[` 形态。context-only 窗口建立的区域只产出 context 字段
    ///   (返回 `restricted` 标记,`parse_ui_status` 据此跳过其余字段)。
    ///
    /// `parse_ui_status` 只消费这份区域。
    fn status_bar_region(&self, agent_id: &str, lines: &[&str]) -> Option<ScreenRegion> {
        self.status_bar_region_detailed(agent_id, lines)
            .map(|(region, _)| region)
    }

    /// [`status_bar_region`] 的内部版:额外返回「窗口是否被约束为
    /// context-only」(restricted = true 时调用方只许抽取 context 字段)。
    fn status_bar_region_detailed(
        &self,
        agent_id: &str,
        lines: &[&str],
    ) -> Option<(ScreenRegion, bool)> {
        let (_, sp) = self.status_matchers.iter().find(|(id, _)| id == agent_id)?;
        let n = lines.len();
        if n == 0 {
            return None;
        }
        let any_field = |text: &str| {
            [&sp.model, &sp.thinking, &sp.permission, &sp.context]
                .iter()
                .any(|re| re.as_ref().is_some_and(|re| re.is_match(text)))
        };
        // Kimi 窄终端截断 footer(`<badge>  <model> thinking: …`,冒号 + 空格
        // + U+2026)先按既有归一化收成 `thinking:…` 再判定 —— 否则逐行检测
        // 失配,模型/权限行被挤出状态栏区域(归一化本身只在 parse 阶段
        // 发生,区域确立必须在同一口径上)。
        let line_matches = |line: &str| {
            if agent_id == "kimi-code" {
                any_field(normalize_kimi_truncated_thinking(line).as_ref())
            } else {
                any_field(line)
            }
        };
        let mut start = n;
        while start > 0 && line_matches(lines[start - 1]) {
            start -= 1;
        }
        if start < n {
            return Some((
                ScreenRegion {
                    start_row: start as u16,
                    end_row: n as u16,
                },
                false,
            ));
        }
        // 跨行结构锚回退:最小底部窗口(k ≤ 3,负例锁定的边界)。含
        // `\n[` 结构锚的模式串(opencode「状态行 + 底边 ╹▀」)全部字段
        // 进窗口;单行模式(kimi / claude / codex)只放行 context —— 只有
        // context 明细存在真实折行(窄终端把括号滚到下一行,既有
        // MINOR-5 用例锁定);model / thinking / permission 的状态形
        // 正文行落在窗口内会被误读成状态栏(实测,见函数文档)。注意
        // 判别不能只看模式串是否含 `\n`:单行模式的否定字符类
        // (`[^)\n]` / `[^\n·]`)同样含该转义,须锚定 `\n[` 形态。
        let multiline_anchor = [&sp.model, &sp.thinking, &sp.permission, &sp.context]
            .iter()
            .any(|re| re.as_ref().is_some_and(|re| re.as_str().contains("\\n[")));
        let window_any_field = |text: &str| {
            if multiline_anchor {
                any_field(text)
            } else {
                sp.context.as_ref().is_some_and(|re| re.is_match(text))
            }
        };
        for k in 1..=3usize.min(n) {
            let joined = lines[n - k..].join("\n");
            if window_any_field(&joined) {
                return Some((
                    ScreenRegion {
                        start_row: (n - k) as u16,
                        end_row: n as u16,
                    },
                    !multiline_anchor,
                ));
            }
        }
        None
    }

    /// 对话框区域:首个「interaction 锚点行 + 结构性证据」成立的行块。
    /// 边界 = 锚点行 → 下缘(锚点下方的当前输入锚点 / 状态栏起点取近者;
    /// 都不在下方 = 帧底)。边界无法确立(下缘 ≤ 锚点行)→ None。
    fn dialog_region(
        &self,
        agent_id: &str,
        lines: &[&str],
        input: Option<ScreenRegion>,
        status_bar: Option<ScreenRegion>,
    ) -> Option<ScreenRegion> {
        let (_, res) = self.matchers.iter().find(|(id, _)| id == agent_id)?;
        let n = lines.len();
        let anchor = (0..n).find(|&row| res.iter().any(|re| re.is_match(lines[row])))?;
        if !self.dialog_structural_evidence(res, lines, anchor) {
            return None;
        }
        let below_anchor = |row: u16| (row as usize > anchor).then_some(row);
        let end = [
            status_bar.and_then(|region| below_anchor(region.start_row)),
            input.and_then(|region| below_anchor(region.start_row)),
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(n as u16);
        if end as usize <= anchor {
            return None;
        }
        Some(ScreenRegion {
            start_row: anchor as u16,
            end_row: end,
        })
    }

    /// 对话框的**结构性证据**(Task 2 spec,三选一):
    /// ① 锚点下方扫出**合法编号选项序列**(与菜单行走同一实现);
    /// ② 锚点 ±12 行内存在**另一条** interaction 锚点(prompt/footer
    ///    双锚形态,如 kimi 问答面板 `? ` + `↑↓ select`、codex 动态
    ///    审批屏的选项行锚点对);
    /// ③ 锚点 ±4 行内 ≥2 行实质内容(含锚点行;已验证问题面板的
    ///    标题/选项体 —— claude AskUserQuestion、opencode 阶段框、
    ///    codex 信任弹窗都靠这条)。孤立一行(如纯滚动出来的旧文案)
    /// 不满足任何一条 → 不成对话框。
    fn dialog_structural_evidence(&self, res: &[Regex], lines: &[&str], anchor: usize) -> bool {
        let after = &lines[(anchor + 1).min(lines.len())..];
        if !self.scan_menu_body(after).1.is_empty() {
            return true;
        }
        if (0..lines.len()).any(|row| {
            row != anchor
                && row.abs_diff(anchor) <= 12
                && res.iter().any(|re| re.is_match(lines[row]))
        }) {
            return true;
        }
        let lo = anchor.saturating_sub(4);
        let hi = anchor.saturating_add(4).min(lines.len().saturating_sub(1));
        let substantive = (lo..=hi)
            .filter(|&row| {
                let line = lines[row];
                !line.trim().is_empty() && !is_chrome_line(line)
            })
            .count();
        substantive >= 2
    }

    /// busy/idle 判定的输入文本:当前可见帧**去掉对话框区域行** ——
    /// 已关闭对话框的旧内容不得否决 idle;当前输入锚点 / 状态栏照常
    /// 参与(工作区只用于 busy veto 与 status 候选,不用于中断/结果/
    /// 失败原因)。
    fn non_dialog_text(&self, agent_id: &str, frame: &ScreenFrame) -> String {
        match self.regions(agent_id, frame).dialog {
            None => frame.text.clone(),
            Some(dialog) => frame
                .text
                .lines()
                .enumerate()
                .filter(|(i, _)| !dialog.contains(*i as u16))
                .map(|(_, line)| line)
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }

    /// waiting 判定(Task 2):只在**当前活动对话框区域**内匹配
    /// interaction_patterns —— assistant 行文、已关闭历史对话框里的
    /// 同款文本不再误报等待。帧为空 → false。
    fn matches(&self, agent_id: &str, frame: &ScreenFrame) -> bool {
        if frame.text.is_empty() {
            return false;
        }
        self.active_dialog(agent_id, frame)
            .is_some_and(|dialog| self.dialog_matches(agent_id, &dialog))
    }

    /// 活动对话框正文是否命中该 agent 的 interaction_patterns。
    /// `matches` 与 pattern health 共用同一份判定(单一实现)。
    fn dialog_matches(&self, agent_id: &str, dialog: &DialogObservation) -> bool {
        self.matchers
            .iter()
            .find(|(id, _)| id == agent_id)
            .is_some_and(|(_, res)| res.iter().any(|re| re.is_match(dialog.text())))
    }

    /// 结构化对话框证据(Task 5 review I2):**不依赖** interaction_patterns,
    /// 只用于 pattern health 的独立判定(不改变 waiting 事件 / 安全事实)。
    ///
    /// 严格条件(任一不满足 → false,宁可 Unknown 也不伪造):
    /// ① 当前帧没有输入锚点(活动对话框会遮住输入框;有输入框 = 不是活动
    ///    对话框);
    /// ② 选项块位于当前可见帧**底部窗口**(≤ [`STRUCTURAL_DIALOG_WINDOW`]
    ///    行,不读 scrollback);
    /// ③ 选项从 1 开始**连续编号**且 ≥2 条(与 `menu_options` 同一
    ///    [`parse_option_line`] 口径);
    /// ④ 选项块上方 ≤ [`STRUCTURAL_QUESTION_SCAN`] 行内存在含 `?` / `？`
    ///    的实质行(审批卡问题行;允许中间夹命令预览 / 空行)。
    ///
    /// 已知不可靠识别面(保持 Unknown,不伪造健康):非编号选择器
    /// (opencode `Allow once   Allow always   Reject` 单行)、无问号的
    /// 确认面板、以及 idle 正则同时失效时「输入框是否在屏」本身不可信。
    pub fn structural_dialog_present(&self, agent_id: &str, frame: &ScreenFrame) -> bool {
        if frame.text.is_empty() {
            return false;
        }
        let lines: Vec<&str> = frame.text.lines().collect();
        let regions = self.regions(agent_id, frame);
        if regions.input.is_some() {
            return false;
        }
        let band_end = regions
            .status_bar
            .map(|region| region.start_row)
            .unwrap_or(lines.len() as u16);
        structural_dialog_window(&lines, band_end)
    }

    /// 该 tab 此刻是否仍在等待确认(interaction_answer 的复验用):
    /// 等价于 poll 里的 waiting 判定(活动对话框区域),但不改任何状态。
    pub fn is_waiting(&self, agent_id: &str, frame: &ScreenFrame) -> bool {
        self.matches(agent_id, frame)
    }

    /// 旧整尾 interaction 正则仍命中、但既无活动对话框又无当前输入锚点
    /// (`regions.input.is_none()`)证明其为行文或已关闭对话框时,
    /// 只读/派发入口必须把结果当 Unknown 而非明确的非等待。
    pub fn waiting_region_unknown(&self, agent_id: &str, frame: &ScreenFrame) -> bool {
        if frame.text.is_empty() || self.matches(agent_id, frame) {
            return false;
        }
        if self.regions(agent_id, frame).input.is_some() {
            return false;
        }
        self.matchers
            .iter()
            .find(|(id, _)| id == agent_id)
            .is_some_and(|(_, res)| res.iter().any(|re| re.is_match(&frame.text)))
    }

    /// busy 正则只落在无法确认已关闭的活动对话框区域时,不能把未命中
    /// 解释为确定不繁忙;若仅落在当前输入锚点之上的已关闭历史对话框内,
    /// 不得重匹配回放旧痕。
    pub fn busy_region_unknown(&self, agent_id: &str, frame: &ScreenFrame) -> bool {
        if frame.text.is_empty() || self.busy_matches(agent_id, frame) {
            return false;
        }
        let regions = self.regions(agent_id, frame);
        if let (Some(dialog), Some(input)) = (regions.dialog, regions.input) {
            if input.start_row >= dialog.end_row {
                return false;
            }
        }
        self.busy_matchers
            .iter()
            .find(|(id, _)| id == agent_id)
            .is_some_and(|(_, res)| res.iter().any(|re| re.is_match(&frame.text)))
    }

    /// 画面此刻是否命中该 agent 的任一模式(waiting 或 idle)。
    ///
    /// Task 5 起失配诊断由 [`PatternHealthTracker`] 按类别各自记账
    /// (waiting / idle / busy / status 的命中集合独立,不共用本方法);
    /// 这个只读谓词保留给公开读取面与回归测试,不改任何状态。
    pub fn any_pattern_matches(&self, agent_id: &str, frame: &ScreenFrame) -> bool {
        self.matches(agent_id, frame) || self.idle_matches(agent_id, frame)
    }

    /// 该 agent 此刻是否处于**空闲待输入**:画面命中 idle_patterns
    /// 且未命中 busy_patterns 否决项(均为区域化判定:idle 沿当前
    /// 可见非对话框面,busy 否决不吞已关闭对话框的旧内容)。
    ///
    /// 运行时配置执行器用它做写入前的状态闸(spec §6.1 闸 3「当前画面
    /// 符合该 Agent 的 idle 判定」)—— 判定的是**当前这一帧**,不依赖
    /// watcher 的多轮稳定性计数(那需要跨轮观察,执行器拿不到)。
    ///
    /// 只读,不改任何状态。
    pub fn is_idle(&self, agent_id: &str, frame: &ScreenFrame) -> bool {
        !frame.text.is_empty()
            && self.idle_matches(agent_id, frame)
            && !self.busy_matches(agent_id, frame)
    }

    /// 当前帧的工作指示否决(未提交输入证明也不得豁免此项);
    /// 只否决当前可见非对话框面,已关闭对话框的旧内容不参项。
    pub fn has_busy_indicator(&self, agent_id: &str, frame: &ScreenFrame) -> bool {
        self.busy_matches(agent_id, frame)
    }

    /// 当前**输入区状态**(Task 3,2026-11-23 spec;2026-11-24 review 两轮
    /// 修复):Empty 必须同时满足 —— ① 当前帧有该 agent 的 idle 输入
    /// 锚点(光标最近的命中行,见 `input_anchor_row`);② 光标位于输入
    /// 区内;③ 输入区内没有用户实质正文。多行框(纯框线底边锚,如
    /// opencode `╹▀…`)的「输入区」= **盒区**:紧邻底边上方、连续同
    /// 左边框 glyph 的行块 [run_top, 锚点行)。盒区内每行须为空白/框
    /// 线行或**状态槽**行(紧邻底边、至多一条的「状态行 + 底边」结构
    /// 锚定行;形似状态行的用户草稿在槽外不得豁免);实质非豁免行 —
    /// 光标行或之下 ⇒ NonEmpty(在光标与底边之间,草稿或不可区分
    /// 内容);光标之上 ⇒ **Unknown**(盒内草稿还是消息区正文无法靠
    /// 文本结构区分,宁可 Unknown 也不制造 Empty/Idle)。单行锚
    /// (kimi `│ > │` / claude `❯`)看提示符后的剩余正文。
    /// 肉眼可见的非空输入 = NonEmpty;其余一切不确定 = Unknown
    /// (无锚点 / 光标在锚点之下或盒区之外 / 帧无正文),一律不得当
    /// Empty。只读,不改任何状态;不使用任何宽泛子串启发式。
    pub fn input_state(&self, agent_id: &str, frame: &ScreenFrame) -> InputState {
        if frame.text.is_empty() {
            return InputState::Unknown;
        }
        let lines: Vec<&str> = frame.text.lines().collect();
        let Some(anchor_row) = self.input_anchor_row(agent_id, &lines, frame.cursor.row) else {
            return InputState::Unknown;
        };
        let Some(anchor_line) = lines.get(anchor_row as usize) else {
            return InputState::Unknown;
        };
        let cursor_row = frame.cursor.row;
        if is_chrome_line(anchor_line) {
            // 多行输入框(锚点行是纯框线底边,如 opencode `╹▀…`)。
            // 盒区 = 紧邻底边上方、连续同左边框 glyph 的行块;glyph 取
            // 底边上方第一行的首个非空白字符(出框行 / 帧顶 = 盒区上界)。
            // 光标在盒区之外(之下或上界之上)= Unknown;盒区内实质非
            // 豁免行按与光标的相对位置判 NonEmpty / Unknown(见 doc)。
            if cursor_row > anchor_row {
                return InputState::Unknown;
            }
            let Some(interior_glyph) = anchor_row
                .checked_sub(1)
                .and_then(|row| lines.get(row as usize))
                .and_then(|line| line.trim_start().chars().next())
            else {
                // 底边之上没有盒区内容行:无内部可检查。
                return InputState::Empty;
            };
            let mut run_top = anchor_row;
            while run_top > 0 {
                let line = lines[(run_top - 1) as usize];
                if !line.trim_start().starts_with(interior_glyph) {
                    break;
                }
                run_top -= 1;
            }
            if cursor_row < run_top {
                // 光标在盒区上界之外(消息区):输入区归属不确定。
                return InputState::Unknown;
            }
            // 状态槽 = 紧邻底边的唯一一条实质结构锚定行(真实 TUI 每框
            // 只渲染一条状态行;紧凑布局下与底边隔一条空白框线行,取
            // anchor-1 / anchor-2 中第一条实质锚定行)。槽外的形似状态
            // 行一律按实质正文处理 —— 用户可能键入 "Build · x" 草稿,
            // 不得被 status_patterns 漂白成 Empty。
            let status_slot = [anchor_row.saturating_sub(1), anchor_row.saturating_sub(2)]
                .into_iter()
                .filter(|&row| row < anchor_row)
                .find(|&row| {
                    let line = lines[row as usize];
                    let stripped: String = line.chars().filter(|c| !is_chrome_char(*c)).collect();
                    !stripped.trim().is_empty()
                        && self.status_line_anchored(
                            agent_id,
                            &lines[row as usize..=anchor_row as usize].join("\n"),
                        )
                });
            for row in run_top..anchor_row {
                let line = lines[row as usize];
                let stripped: String = line.chars().filter(|c| !is_chrome_char(*c)).collect();
                if stripped.trim().is_empty() || Some(row) == status_slot {
                    continue;
                }
                return if row >= cursor_row {
                    InputState::NonEmpty
                } else {
                    InputState::Unknown
                };
            }
            return InputState::Empty;
        }
        if cursor_row == anchor_row {
            // 单行锚点(kimi `│ > │` / claude `❯`):提示符后的正文 =
            // 该行**最末一次** idle 匹配(find_iter().last(),取右端
            // 最远者)之后,剥掉制表框线 glyph。
            let Some((_, res)) = self.idle_matchers.iter().find(|(id, _)| id == agent_id) else {
                return InputState::Unknown;
            };
            let remainder = res
                .iter()
                .filter_map(|re| re.find_iter(anchor_line).last())
                .max_by_key(|matched| matched.end())
                .map(|matched| &anchor_line[matched.end()..])
                .unwrap_or(anchor_line);
            let body: String = remainder.chars().filter(|c| !is_chrome_char(*c)).collect();
            return if body.trim().is_empty() {
                InputState::Empty
            } else {
                InputState::NonEmpty
            };
        }
        // 单行锚点而光标不在锚点行(锚点行非纯框线):输入区归属不确定。
        InputState::Unknown
    }

    /// 最近一轮的结构化屏幕观察(Task 3,2026-11-23 spec)。从未观察 /
    /// 已清除的 tab 返回缺省 Unknown 观察(`ScreenObservation::absent`),
    /// 调用方不得当当前帧证据。只读,不改任何状态。
    pub fn screen_activity(&self, tab_id: &str) -> ScreenObservation {
        self.screen_observations
            .get(tab_id)
            .cloned()
            .unwrap_or_else(ScreenObservation::absent)
    }

    /// 当前 tab 的 pattern health 快照(Task 5):固定 4 类、
    /// 只含枚举 / 计数 / 尺寸 / 固定短码,无屏幕正文。从未观察的 tab
    /// 返回空集合(调用方不得据此推断 `healthy`)。
    pub fn pattern_health(&self, tab_id: &str) -> Vec<PatternHealthSnapshot> {
        self.pattern_health.snapshots(tab_id)
    }

    /// 取走本轮累计的 pattern 失配上报(glue 层写零正文日志)。
    pub fn take_pattern_health_reports(&mut self) -> Vec<PatternHealthReport> {
        self.pattern_health.take_reports()
    }

    /// 只读观察识别光标所在的单行编辑正文。共享的空闲、取消和输入闸继续
    /// 使用原 input_state；这个识别仅在其返回 Unknown 时补充 NonEmpty。
    pub fn observed_single_line_draft_layout(
        &self,
        agent_id: &str,
        frame: &ScreenFrame,
    ) -> &'static str {
        use unicode_width::UnicodeWidthStr;
        if !matches!(agent_id, "kimi-code" | "claude-code" | "codex") {
            return "agent_unsupported";
        }
        if frame.cursor.row >= frame.rows || frame.cursor.col >= frame.cols {
            return "cursor_outside";
        }
        let lines: Vec<_> = frame.text.lines().collect();
        let row = usize::from(frame.cursor.row);
        let Some(line) = lines.get(row).copied() else {
            return "cursor_outside";
        };
        let status_row = match self.status_bar_region_detailed(agent_id, &lines) {
            Some((_, true)) => return "footer_restricted",
            Some((status, false)) => usize::from(status.start_row),
            None if agent_id == "codex" => {
                // 真实 Codex 状态栏中的显示名可带空格和括号。仅用紧邻输入区
                // 的末行结构辅助草稿观察，独立于运行时模型字段解析。
                let Some((offset, footer)) = lines[row + 1..]
                    .iter()
                    .take(3)
                    .enumerate()
                    .find(|(_, line)| !line.trim().is_empty())
                else {
                    return "footer_missing";
                };
                let Some((model, location)) = footer.trim().split_once(" · ") else {
                    return "footer_missing";
                };
                if model.is_empty()
                    || !model.bytes().any(|byte| byte.is_ascii_alphanumeric())
                    || !model
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b" ._+-()[]/".contains(&byte))
                    || location.trim().is_empty()
                {
                    return "footer_missing";
                }
                let footer_row = row + 1 + offset;
                let tail_rows: Vec<(usize, &str)> = lines[footer_row + 1..]
                    .iter()
                    .enumerate()
                    .filter(|(_, line)| !line.trim().is_empty())
                    .map(|(i, line)| (footer_row + 1 + i, *line))
                    .collect();
                // Codex 0.172.0 在首回合结束后会把会话标题拼到状态栏末尾
                // (`  <model> · <cwd> · <title>`)，在较窄宽度下按实际列宽折成
                // 1–2 条紧邻的精确 2 空格缩进续行（前一行加上续行首词超过终端列宽上界，
                // 且在 ` ·` / `/` / `-` 处断行或已含两个 ` · `，或续行含 ` · ` / 以 `· ` 开头），
                // 其下可有至多一条完整 F2 warning 行。任何未折行附带正文、>2 空格右对齐提示、
                // 无缩进、空行间隔、prompt/dialog/选项前缀或超过 2 条续行一律继续拒绝。
                let is_wrapped_continuation = |prev: &str, raw: &str| {
                    let prev_trim = prev.trim_end();
                    let trimmed = raw.trim();
                    let digits_prefix = trimmed
                        .as_bytes()
                        .iter()
                        .take_while(|b| b.is_ascii_digit())
                        .count();
                    let after_digits = &trimmed[digits_prefix..];
                    let is_numbered_choice = digits_prefix > 0
                        && (after_digits.starts_with(". ") || after_digits.starts_with(") "));
                    let is_checkbox_choice = trimmed.starts_with("[ ]")
                        || trimmed.starts_with("[x]")
                        || trimmed.starts_with("[X]");
                    let sep_w =
                        usize::from(!(prev_trim.ends_with('/') || prev_trim.ends_with('-')));
                    let mut words = trimmed.split_whitespace();
                    let first_token = words.next().unwrap_or("");
                    let head_w = if first_token == "·" {
                        words.next().map_or_else(
                            || UnicodeWidthStr::width(first_token),
                            |next| {
                                UnicodeWidthStr::width(first_token)
                                    + 1
                                    + UnicodeWidthStr::width(next)
                            },
                        )
                    } else {
                        UnicodeWidthStr::width(first_token)
                    };
                    let wrap_limit = usize::from(frame.cols).saturating_sub(4);
                    let wrapped_at_width = frame.cols >= 20
                        && UnicodeWidthStr::width(prev_trim) + sep_w + head_w > wrap_limit;
                    footer.starts_with("  ")
                        && !footer.starts_with("   ")
                        && raw.starts_with("  ")
                        && !raw.starts_with("   ")
                        && !trimmed.is_empty()
                        && !codex_full_f2_warning(trimmed)
                        && !trimmed.starts_with([
                            '›', '❯', '•', '◦', '│', '╭', '╰', '─', '?', '⚠', '┌', '└', '├', '┤',
                            '┬', '┴', '┼', '║', '╔', '╚', '▶', '▸', '>', '-', '*',
                        ])
                        && !is_numbered_choice
                        && !is_checkbox_choice
                        && trimmed.chars().all(|ch| !ch.is_control())
                        && wrapped_at_width
                        && (prev_trim.ends_with(" ·")
                            || prev_trim.ends_with('/')
                            || prev_trim.ends_with('-')
                            || prev_trim.matches(" · ").count() >= 2
                            || trimmed.contains(" · ")
                            || trimmed.starts_with("· "))
                };
                let (cont_rows, has_trailing_warning) = match tail_rows.last() {
                    Some((_, last)) if codex_full_f2_warning(last.trim()) => {
                        (&tail_rows[..tail_rows.len() - 1], true)
                    }
                    _ => (tail_rows.as_slice(), false),
                };
                if cont_rows.len() > 2 {
                    return "codex_footer_multiple_rows";
                }
                let mut prev_idx = footer_row;
                let mut prev_line: &str = footer;
                for &(idx, raw) in cont_rows {
                    if idx != prev_idx + 1 || !is_wrapped_continuation(prev_line, raw) {
                        return if tail_rows.len() == 1 && !has_trailing_warning {
                            "codex_footer_extra_row"
                        } else {
                            "codex_footer_multiple_rows"
                        };
                    }
                    prev_idx = idx;
                    prev_line = raw;
                }
                footer_row
            }
            None => return "footer_missing",
        };
        if status_row <= row || status_row > row + 4 {
            return "footer_position";
        }
        let text = line.trim_start_matches([' ', '\u{a0}']);
        let upper = row.checked_sub(1).map_or("", |i| lines[i].trim());
        let lower = lines.get(row + 1).map_or("", |line| line.trim());
        let divider = |text: &str| text.chars().count() >= 3 && text.chars().all(|ch| ch == '─');
        let kimi_box = |text: &str, start: char, end: char| {
            text.strip_prefix(start)
                .and_then(|text| text.strip_suffix(end))
                .is_some_and(divider)
        };
        let (prefix, box_end, body) = match agent_id {
            "kimi-code"
                if kimi_box(upper, '╭', '╮')
                    && kimi_box(lower, '╰', '╯')
                    && UnicodeWidthStr::width(upper) == UnicodeWidthStr::width(lower) =>
            {
                (
                    "│ > ",
                    row + 2,
                    text.strip_prefix("│ > ")
                        .and_then(|text| text.strip_suffix('│')),
                )
            }
            "claude-code"
                if divider(upper)
                    && divider(lower)
                    && UnicodeWidthStr::width(upper) == UnicodeWidthStr::width(lower) =>
            {
                ("❯", row + 2, text.strip_prefix('❯'))
            }
            "codex" => ("› ", row + 1, text.strip_prefix("› ")),
            _ => return "box_geometry",
        };
        let Some(body) = body.map(|body| body.trim_end_matches([' ', '\u{a0}'])) else {
            return "input_row_shape";
        };
        let payload = body.trim_start_matches([' ', '\u{a0}']);
        if payload.is_empty()
            || !payload.bytes().all(|byte| (b' '..=b'~').contains(&byte))
            || (agent_id == "codex" && payload == "Ask Codex to do anything")
        {
            return "input_text_unproven";
        }
        if box_end > status_row
            || lines[box_end..status_row]
                .iter()
                .any(|line| !line.trim().is_empty())
        {
            return "rows_below_input";
        }
        let caret = UnicodeWidthStr::width(&line[..line.len() - text.len()])
            + UnicodeWidthStr::width(prefix)
            + UnicodeWidthStr::width(body);
        if caret != usize::from(frame.cursor.col) {
            return "cursor_alignment";
        }
        if self.active_dialog(agent_id, frame).is_some()
            || self.waiting_region_unknown(agent_id, frame)
            || self.structural_dialog_present(agent_id, frame)
        {
            return "dialog_uncertain";
        }
        if self.busy_region_unknown(agent_id, frame) || self.has_busy_indicator(agent_id, frame) {
            return "busy";
        }
        "recognized"
    }

    /// 仅为同帧的多行拒绝生成闭集诊断；绝不改变输入状态或授权。
    #[cfg(any(test, feature = "isolated-test"))]
    pub fn observed_codex_multiple_footer_diagnostic(
        &self,
        frame: &ScreenFrame,
    ) -> Option<&'static str> {
        if self.observed_single_line_draft_layout("codex", frame) != "codex_footer_multiple_rows" {
            return None;
        }
        let lines: Vec<_> = frame.text.lines().collect();
        let row = usize::from(frame.cursor.row);
        let footer = row
            + 1
            + lines
                .get(row + 1..)?
                .iter()
                .take(3)
                .position(|line| !line.trim().is_empty())?;
        let mut tail = lines
            .get(footer + 1..)?
            .iter()
            .map(|line| line.trim())
            .filter(|line| !line.is_empty());
        let first = tail.next()?;
        let second = tail.next()?;
        if tail.next().is_some() {
            return Some("codex_footer_three_or_more");
        }
        Some(
            match (codex_full_f2_warning(first), codex_full_f2_warning(second)) {
                (true, true) => "codex_footer_two_warnings",
                (true, false) => "codex_footer_warning_then_other",
                (false, true) => "codex_footer_other_then_warning",
                (false, false) => "codex_footer_two_other_rows",
            },
        )
    }

    /// 本轮屏幕观察的计算(Task 3,2026-11-23 spec):
    /// - 活动对话框在屏 → `Waiting`(等待优先于一切 idle 判定);
    /// - 否则与上一帧指纹不同且 resize 代际未变 → 真实非 resize 变化
    ///   → `Active`(静态 busy veto、内部 running 都不是 Active);
    /// - 否则「idle 锚点 + 输入区 Empty + 无 busy veto + 非 resize 变化后
    ///   连续稳定帧(沿用 busy/idle 的 Stability 口径)」→ `IdleCandidate`;
    /// - 其余一律 `Unknown`。
    fn compute_screen_observation(
        &self,
        obs: &TabObservation,
        is_waiting: bool,
    ) -> ScreenObservation {
        let base = || ScreenObservation {
            activity: ScreenActivity::Unknown,
            input_state: InputState::Unknown,
            captured_at: obs.frame.captured_at,
            frame_fingerprint: obs.frame.frame_fingerprint.clone(),
            resize_generation: obs.resize_generation,
        };
        let Some(agent) = obs.agent_id.as_deref() else {
            return base();
        };
        if obs.frame.text.is_empty() {
            return base();
        }
        let mut input_state = self.input_state(agent, &obs.frame);
        if input_state == InputState::Unknown
            && !is_waiting
            && self.observed_single_line_draft_layout(agent, &obs.frame) == "recognized"
        {
            input_state = InputState::NonEmpty;
        }
        if is_waiting {
            return ScreenObservation {
                activity: ScreenActivity::Waiting,
                input_state,
                ..base()
            };
        }
        // 真实非 resize 变化:指纹变且代际未变(代际变 = resize 重排伪变化,
        // 与 busy/idle 的 E19 口径一致)。首轮(无上一帧)是基线,不算变化。
        let prev = self.screen_observations.get(&obs.tab_id);
        let resized = prev.is_some_and(|p| p.resize_generation != obs.resize_generation);
        let changed = prev.is_some_and(|p| p.frame_fingerprint != obs.frame.frame_fingerprint);
        if changed && !resized {
            return ScreenObservation {
                activity: ScreenActivity::Active,
                input_state,
                ..base()
            };
        }
        // IdleCandidate:非 resize 变化后已连续稳定 IDLE_THRESHOLD 帧
        // (armed/reported 沿用 Stability 语义)+ idle 锚点 + 输入区 Empty +
        // 无 busy veto。busy/idle 分支没跑过(无 agent/空帧)的 tab 无
        // stability 轨迹,直接 Unknown。
        let Some(entry) = self.stability.get(&obs.tab_id) else {
            return ScreenObservation {
                input_state,
                ..base()
            };
        };
        let idle_candidate = entry.unchanged >= IDLE_THRESHOLD
            && (entry.idle_armed || entry.idle_reported)
            && self.idle_matches(agent, &obs.frame)
            && !self.busy_matches(agent, &obs.frame)
            && input_state == InputState::Empty;
        ScreenObservation {
            activity: if idle_candidate {
                ScreenActivity::IdleCandidate
            } else {
                ScreenActivity::Unknown
            },
            input_state,
            ..base()
        }
    }

    /// 从画面尾部解析数字菜单选项,供前端渲染快捷回答按钮。
    /// 定位第一个命中该 agent interaction_patterns 的行(菜单 prompt;
    /// kimi 的 'Approve once' 模式也会命中选项行,但 prompt 行在其上,
    /// 第一个命中更稳),其后扫描 `N. label` 编号行:从 1 开始严格递
    /// 增,非编号行(空行 / `$ cmd` / footer / 状态栏)跳过,编号断序
    /// 即停,上限 9 个。无 prompt 行或无合法编号序列 → 空(前端退化
    /// 为只有聚焦/忽略按钮)。
    /// 从**当前活动对话框区域**解析数字菜单选项,供前端渲染快捷回答
    /// 按钮。区域内定位第一个命中该 agent interaction_patterns 的行
    /// (菜单 prompt;kimi 的 'Approve once' 模式也会命中选项行,但
    /// prompt 行在其上,第一个命中更稳),其后扫描 `N. label` 编号行:
    /// 从 1 开始严格递增,非编号行(空行 / `$ cmd` / footer / 状态栏)
    /// 跳过,编号断序即停,上限 9 个。无 prompt 行或无合法编号序列 →
    /// 空(前端退化为只有聚焦/忽略按钮)。
    pub fn menu_options(&self, agent_id: &str, frame: &ScreenFrame) -> Vec<MenuOption> {
        self.active_dialog(agent_id, frame)
            .and_then(|dialog| self.menu_prompt_and_options(agent_id, dialog.text()))
            .map(|parsed| parsed.options)
            .unwrap_or_default()
    }
    /// menu_options 的内部版(2026-09-29,P0):同时返回命中行(问题行,
    /// trim 后)与选项列表 —— waiting 指纹用。无 prompt 行或解析不到
    /// 任何选项 → None(调用方退回规范化 excerpt)。
    /// 2026-09-29 复审 #2:返回结构的 `prelude` 段是「问题行与首个选项
    /// 之间的预览内容行」(审批卡的 `$ <cmd>` 命令预览等;剥 spinner
    /// 帧字符、去空白行、每行截 120 字符、至多 6 行防御)—— 它是
    /// waiting 语义的一部分,必须进指纹,否则同菜单换命令的连续审批
    /// 会被去抖吞掉。复审第二轮 #7:每条预览行是 (截断前完整字符数,
    /// 截断后内容) —— 两条不同长命令共享前 120 字符时靠全长区分,
    /// 防撞指纹吞等待。
    fn menu_prompt_and_options(&self, agent_id: &str, tail: &str) -> Option<MenuParse> {
        let (_, res) = self.matchers.iter().find(|(id, _)| id == agent_id)?;
        let lines: Vec<&str> = tail.lines().collect();
        let start = lines
            .iter()
            .position(|l| res.iter().any(|re| re.is_match(l)))?;
        let (prelude, options) = self.scan_menu_body(&lines[start + 1..]);
        if options.is_empty() {
            return None;
        }
        Some(MenuParse {
            prompt: lines[start].trim().to_string(),
            prelude,
            options,
        })
    }

    /// 菜单行走(唯一实现;menu_prompt_and_options 与对话框结构性
    /// 证据①共用):从 prompt 行之后的行解析「预览内容行(prelude)
    /// + 合法编号选项序列」。非编号行在选项开始前记 prelude(剥
    /// spinner 帧字符、截 120 字符、≤6 行);形似编号但序不对位的行
    /// 在选项开始前跳过(不进 prelude 也不进选项,复审第二轮 #8 的
    /// 刻意残余);选项开始后的非编号行静默跳过,编号断序即停。
    fn scan_menu_body(&self, lines: &[&str]) -> (Vec<(usize, String)>, Vec<MenuOption>) {
        let mut options = Vec::new();
        let mut prelude: Vec<(usize, String)> = Vec::new();
        let mut expect = 1u32;
        for line in lines {
            let Some((n, label)) = parse_option_line(line) else {
                // 首个选项出现之前的非编号行 = 预览内容(命令行 / 文件路径
                // 等),记入 prelude;选项开始之后(footer / Tip / spinner)
                // 不再收录。
                if options.is_empty() && prelude.len() < 6 {
                    let cleaned: String = line
                        .chars()
                        .filter(|c| !is_spinner_frame_char(*c))
                        .collect();
                    let cleaned = cleaned.trim();
                    if !cleaned.is_empty() {
                        // #7:全长在截断前取(字符数,与 take(120) 同单位)。
                        let full_len = cleaned.chars().count();
                        prelude.push((full_len, cleaned.chars().take(120).collect()));
                    }
                }
                continue;
            };
            if n != expect {
                if options.is_empty() {
                    // 还没收到 1.,继续找(防 prompt 行自身被解析)。
                    // 2026-09-29 复审第二轮 #8(刻意接受的残余风险):形似
                    // 编号但序号不对位的预览行(如命令输出里的「2. xxx」)
                    // 既不进 prelude 也不进选项 —— 预览差异若只落在这种行
                    // 上指纹不变,极端下同菜单换命令仍可能撞指纹;四角中的
                    // 四角,出现时再处理。
                    continue;
                }
                break;
            }
            options.push(MenuOption {
                key: n.to_string(),
                label,
            });
            expect += 1;
            if options.len() >= 9 {
                break;
            }
        }
        (prelude, options)
    }

    fn idle_matches(&self, agent_id: &str, frame: &ScreenFrame) -> bool {
        if frame.text.is_empty() {
            return false;
        }
        let text = self.non_dialog_text(agent_id, frame);
        self.idle_matchers
            .iter()
            .find(|(id, _)| id == agent_id)
            .is_some_and(|(_, res)| res.iter().any(|re| re.is_match(&text)))
    }

    /// idle 判定的否决项(2026-09-01):尾部命中该 agent 的任一
    /// busy_patterns(如 kimi-code 后台任务运行中的静态状态栏
    /// `[N tasks running]`)= 仍在工作。空表 agent 恒 false(无否决)。
    fn busy_matches(&self, agent_id: &str, frame: &ScreenFrame) -> bool {
        if frame.text.is_empty() {
            return false;
        }
        let text = self.non_dialog_text(agent_id, frame);
        self.busy_matchers
            .iter()
            .find(|(id, _)| id == agent_id)
            .is_some_and(|(_, res)| res.iter().any(|re| re.is_match(&text)))
    }

    /// Idle 事件的画面摘要(2026-09-01):取「输入框上方」的最后几行实质
    /// 内容(agent 最后的输出),而不是尾部 3 行 —— 对 kimi-code 这类
    /// 输入框常驻底部的 TUI,`excerpt()` 恒等于输入框边框、模型状态行与
    /// context 行,推给 IM 毫无信息量。实现:定位最后一个命中该 agent
    /// 的 idle_patterns 的行(输入框本体),取其前的行,丢弃纯边框线
    /// (整行由制表框线字符/空白组成),取最后 3 个非空行;定位不到或上方无
    /// 实质内容时回退 `excerpt()`。
    fn idle_excerpt(&self, agent_id: &str, frame: &ScreenFrame) -> String {
        // Task 2:输入框上方摘要沿**当前可见非对话框面**取(已关闭对话框
        // 的旧内容不参与);定位不到输入框时回退该面的尾部 3 行。
        let text = self.non_dialog_text(agent_id, frame);
        let fallback = || Self::excerpt(&text);
        let Some((_, res)) = self.idle_matchers.iter().find(|(id, _)| id == agent_id) else {
            return fallback();
        };
        let lines: Vec<&str> = text.lines().collect();
        let Some(box_line) = lines
            .iter()
            .rposition(|l| res.iter().any(|re| re.is_match(l)))
        else {
            return fallback();
        };
        let content: Vec<&str> = lines[..box_line]
            .iter()
            .filter(|l| !l.trim().is_empty())
            .filter(|l| !is_chrome_line(l))
            .copied()
            .collect();
        if content.is_empty() {
            return fallback();
        }
        let start = content.len().saturating_sub(3);
        let joined = content[start..].join(" / ");
        if joined.chars().count() <= 200 {
            joined
        } else {
            joined.chars().skip(joined.chars().count() - 200).collect()
        }
    }

    /// 「正在做什么」概况(2026-09-17):Busy 事件与 agent_status_snapshot
    /// 的 running 条目共用 —— 取输入框上方的实质内容(同 idle_excerpt
    /// 口径),定位不到输入框时回退尾部 3 行。
    pub fn activity_excerpt(&self, agent_id: &str, frame: &ScreenFrame) -> String {
        self.idle_excerpt(agent_id, frame)
    }

    /// 状态栏字段解析(2026-09-20):按该 agent 的 status_patterns 从快照
    /// 尾部抽取模型 / thinking / 权限模式 / context。每段独立:正则未配
    /// 或未命中即 None。permission 的「缺省补 manual」规则:配了
    /// permission 正则但没命中、而 thinking 或 model 命中(状态行确在屏上,
    /// 如 kimi-code 2.x 的 manual 模式不渲染模式 badge;v2.3.5 review
    /// NIT-3:model 一并作证据 —— 裸 ` thinking` 无档位形态 thinking
    /// 不命中但 model 命中,同是 footer 在屏)→ "manual";状态行
    /// 本身不在屏(都不命中)时不猜,None。全空返回 None。
    /// Task 2:只消费**底部状态栏区域**(status_bar_region);工作区里
    /// 形似状态行的 prose 自然出局。状态行不在屏(区域确立不了)→
    /// None,不拿任意屏幕文字凑证据。restricted = 区域由「单行模式的
    /// context-only 底部窗口」建立(Task 4 review):只允许抽取
    /// context 字段,其余字段一律 None —— 窗口正文里恰好同时有
    /// model/thinking/permission 形行时不得借窗口成证据。
    pub fn parse_ui_status(&self, agent_id: &str, frame: &ScreenFrame) -> Option<AgentUiStatus> {
        let lines: Vec<&str> = frame.text.lines().collect();
        let (region, restricted) = self.status_bar_region_detailed(agent_id, &lines)?;
        let tail = lines[region.start_row as usize..region.end_row as usize].join("\n");
        if tail.is_empty() {
            return None;
        }
        let (_, sp) = self.status_matchers.iter().find(|(id, _)| id == agent_id)?;
        // Kimi Code 2.6.1 窄终端 footer:`<badge>  <model> thinking: …`
        // (档位槽被截成「空格 + U+2026」)。编译期正则只认 `thinking:…`;
        // 归一化 **精确 badge 行首** 的 footer 行,让既有 model /
        // permission 收尾命中。档位本身不在屏上 → thinking 仍为 None。
        // 只动 badge 行:transcript prose(`Still thinking: …`)不受影响。
        //
        // 归一化之前先剔除「精确 badge + thinking 槽、但 badge 与槽之间
        // 没有真实模型 token」的行(台账 252):那些行的模型段已被窄终端
        // 整个截掉,归一化 + badge 可选组会把 badge 误读成模型并补出
        // manual 权限(假证据);其余行(真实模型帧 / goal 帧 / Context)
        // 原样保留。
        let normalized;
        let joined;
        let tail = if agent_id == "kimi-code" {
            let filtered: Vec<&str> = tail
                .lines()
                .filter(|line| !kimi_badge_line_missing_model(line))
                .collect();
            joined = filtered.join("\n");
            normalized = normalize_kimi_truncated_thinking(&joined);
            normalized.as_ref()
        } else {
            tail.as_str()
        };
        let grab = |re: &Option<Regex>| {
            re.as_ref()
                .and_then(|re| re.captures(tail))
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let (model, thinking, permission) = if restricted {
            (None, None, None)
        } else {
            let model = grab(&sp.model);
            let thinking = grab(&sp.thinking).map(|s| s.to_lowercase());
            let mut permission = grab(&sp.permission).map(|s| s.to_lowercase());
            if permission.is_none()
                && (thinking.is_some() || model.is_some())
                && sp.permission.is_some()
            {
                permission = Some("manual".into());
            }
            (model, thinking, permission)
        };
        let (context_pct, context_detail) = match &sp.context {
            Some(re) => match re.captures(tail) {
                Some(c) => (
                    c.get(1).and_then(|m| m.as_str().parse::<u32>().ok()),
                    c.get(2)
                        .map(|m| m.as_str().trim().to_string())
                        .filter(|s| !s.is_empty()),
                ),
                None => (None, None),
            },
            None => (None, None),
        };
        let status = AgentUiStatus {
            model,
            thinking,
            permission,
            context_pct,
            context_detail,
        };
        if status.is_empty() {
            None
        } else {
            Some(status)
        }
    }

    /// Some→None 保留语义(poll 的状态栏解析段)的读取端(2026-09-20
    /// review MAJOR-2):该 tab 是否有保留的状态栏值。src-tauri 事件层的
    /// 模型库绑定兜底补发据此判断 —— 有保留值时屏幕上解析出的完整状态
    /// 仍在卡片上展示,不能用仅含绑定模型的兜底状态覆盖。
    pub fn has_retained_status(&self, tab_id: &str) -> bool {
        self.last_status.contains_key(tab_id)
    }

    /// 保留的状态栏值本体(2026-09-24,发版评审 I-1):模型库变更自愈
    /// 路径以保留值为底重算绑定兜底 —— 保留值里的屏幕段(thinking /
    /// permission / context)不能被仅含新模型的兜底状态覆盖。返回的是
    /// 屏幕解析原文(未 finalize:未 scrub、未补兜底模型)。
    pub fn retained_status(&self, tab_id: &str) -> Option<&AgentUiStatus> {
        self.last_status.get(tab_id)
    }

    /// 稳定空闲帧的运行时证明。与 legacy Idle 事件的最小正确关系
    /// (2026-11-24 review):证明要求 `idle_reported`,而 Idle 事件自
    /// 2026-11-24 起要求**同一稳定帧**输入区证明为空
    /// (`InputState::Empty`)+ 无 busy veto;再叠加此处对当前帧的
    /// tail hash / resize 代际 / is_idle 逐字复核 —— 证明的发布被
    /// 传递加强:带用户草稿的稳定帧永远到不了 `idle_reported`,
    /// 当前帧与稳定帧不一致(草稿/变化)也被 hash 闸拦下。证明本身
    /// 不加额外输入区检查(避免双口径漂移),单调签发序号语义不变。
    pub fn runtime_idle_proof(&self, obs: &TabObservation) -> Option<RuntimeIdleProof> {
        let agent = obs.agent_id.as_ref()?;
        let generation = obs.instance_generation.as_ref()?;
        let stable = self.stability.get(&obs.tab_id)?;
        if obs.fg_unknown.is_some()
            || !stable.idle_reported
            || stable.unchanged < IDLE_THRESHOLD
            || stable.agent_id.as_ref() != Some(agent)
            || stable.instance_generation.as_ref() != Some(generation)
            || stable.tail_hash != runtime_tail_fingerprint(&obs.frame.tail(OBSERVATION_TAIL_LINES))
            || stable.last_resize_gen != Some(obs.resize_generation)
            || !self.is_idle(agent, &obs.frame)
            || self.is_waiting(agent, &obs.frame)
        {
            return None;
        }
        Some(RuntimeIdleProof {
            agent_id: agent.clone(),
            instance_generation: generation.clone(),
            tail_fingerprint: stable.tail_hash,
            resize_generation: obs.resize_generation,
            sampled_at: stable.last_observed_at?,
            sample_seq: next_idle_proof_seq(),
        })
    }

    /// 当前真实poll语境，独立于UI边沿是否重发；首轮Running占位不产生Busy。
    pub fn safety_observation_state(
        &self,
        observation: &TabObservation,
    ) -> Option<SafetyObservationState> {
        if observation.fg_unknown.is_some() {
            return None;
        }
        let agent = observation.agent_id.as_ref()?;
        let generation = observation.instance_generation.as_ref()?;
        if self.is_waiting(agent, &observation.frame) {
            return Some(SafetyObservationState::Waiting);
        }
        if self.has_busy_indicator(agent, &observation.frame) {
            return Some(SafetyObservationState::Busy);
        }
        self.safety_activity
            .get(&observation.tab_id)
            .filter(|(known_agent, known_generation, _)| {
                known_agent == agent && known_generation.as_deref() == Some(generation.as_str())
            })
            .map(|(_, _, state)| *state)
    }

    pub fn poll(&mut self, observations: &[TabObservation]) -> Vec<InteractionEvent> {
        use crate::agents::catalog::ANTIGRAVITY_CLI_ID;

        let mut events = Vec::new();
        // pattern health 的命中时刻口径:本轮统一取一次墙钟毫秒。
        let round_now_ms = system_time_ms();
        // 先处理观察到的 tab
        for obs in observations {
            // 识别不确定(2026-10-01):整轮跳过 —— 不迁前台状态、不计
            // 退出去抖、不评估 waiting/busy/idle/状态栏,保持上一轮的事
            // 实认定。真实退出在检测恢复后以「确认 None」走既有去抖;
            // tab 仍算已观察(在 observations 里),gone 清理不受影响。
            if obs.fg_unknown.is_some() {
                // 识别不确定:整轮跳过该 tab,已存的屏幕观察一并清除 —
                // 不确定身份的画面不得继续当当前证据(Task 3)。
                self.screen_observations.remove(&obs.tab_id);
                // pattern health 不同:识别不确定是**不可判定轮**,既不计
                // 数也不清已有 streak(review I3);身份恢复后按同一代号
                // 继续,换代由 update 的身份闸重置。
                continue;
            }
            // 前台 agent 出现/退出迁移(2026-08-21):对比上一轮识别结果。
            // 首轮观察只建基线 —— app 启动时已在跑的 agent 不应触发一批
            // Appeared(存量感知走 coding_targets / waiting 回填)。
            // 切换(old→new)只发 Exited(old)、不补 Appeared(new):退出/
            // 换人是 chat 要立刻感知的(绑定失效),新 agent 的出现由它自己
            // 后续的 waiting/idle 事件表达,避免一次切换两条噪音。
            let is_agy = obs.agent_id.as_deref() == Some(ANTIGRAVITY_CLI_ID);
            if self.fg_baselined.insert(obs.tab_id.clone()) {
                self.foreground_agents
                    .insert(obs.tab_id.clone(), obs.agent_id.clone().unwrap_or_default());
                if is_agy {
                    events.push(InteractionEvent::AgentAppeared {
                        tab_id: obs.tab_id.clone(),
                        agent_id: ANTIGRAVITY_CLI_ID.to_owned(),
                    });
                }
            } else {
                let prev = self
                    .foreground_agents
                    .get(&obs.tab_id)
                    .cloned()
                    .unwrap_or_default();
                let cur = obs.agent_id.clone().unwrap_or_default();
                if cur.is_empty() {
                    // 本轮识别不到前台 agent(ps 单轮瞬时失败会让所有 tab
                    // 一起翻 None / Ctrl-Z 挂起 / tmux 切走)。去抖
                    // (2026-08-21 review R1):连续 ≥FG_EXIT_DEBOUNCE_ROUNDS
                    // 轮 None 才发 Exited —— 单轮即发 = 一次 ps 失败把每个
                    // 活着的 tab 都误报退出(前端解绑 + toast 轰炸,Appeared
                    // 还修不回来);真实退出延迟 ≤2 轮 × 2s ≈ 4s,可接受。
                    // 去抖期间 foreground_agents 保持原 agent 不变:恢复时
                    // 直接回 Some,不产生「退出又出现」的中间态。
                    if !prev.is_empty() {
                        let missing = self.fg_missing.entry(obs.tab_id.clone()).or_insert(0);
                        *missing += 1;
                        if prev == ANTIGRAVITY_CLI_ID || *missing >= FG_EXIT_DEBOUNCE_ROUNDS {
                            self.fg_missing.remove(&obs.tab_id);
                            self.foreground_agents
                                .insert(obs.tab_id.clone(), String::new());
                            events.push(InteractionEvent::AgentExited {
                                tab_id: obs.tab_id.clone(),
                                agent_id: prev,
                            });
                            // 状态栏缓存随退出失效(2026-09-20):旧 agent 的
                            // 状态不再代表该 tab;前端卡片由 Exited 摘除。
                            self.last_status.remove(&obs.tab_id);
                            // pattern health(review I3):真实退出必须清旧
                            // 计数 —— 即使实例代号未知,同名 agent 重启也
                            // 不得继承旧 streak 立即误报。换代(Some→Some)
                            // 走 update 的身份闸,不在这里误清新实例状态。
                            self.pattern_health.remove_tab(&obs.tab_id);
                        }
                    }
                } else if prev != cur {
                    // Some 到达且与上一轮不同:计数清零;空→Some 发
                    // Appeared;Some→Some 切换立即发 Exited(prev)并更新
                    // (切换保持「只发 Exited 不补 Appeared」的既有语义,
                    // 新 agent 的出现由它后续的 waiting/idle 事件表达)。
                    self.fg_missing.remove(&obs.tab_id);
                    if prev.is_empty() {
                        events.push(InteractionEvent::AgentAppeared {
                            tab_id: obs.tab_id.clone(),
                            agent_id: cur.clone(),
                        });
                    } else {
                        events.push(InteractionEvent::AgentExited {
                            tab_id: obs.tab_id.clone(),
                            agent_id: prev,
                        });
                        // 切换:清掉旧 agent 的状态栏缓存,新 agent 的
                        // 首个解析结果下方会作为全量更新重发。
                        self.last_status.remove(&obs.tab_id);
                        if is_agy {
                            events.push(InteractionEvent::AgentAppeared {
                                tab_id: obs.tab_id.clone(),
                                agent_id: cur.clone(),
                            });
                        }
                    }
                    self.foreground_agents.insert(obs.tab_id.clone(), cur);
                } else {
                    // Some 到达且与上一轮相同(识别恢复 / 持续前台):
                    // 去抖计数清零(2026-08-21 review R1,防「单轮 None +
                    // 恢复」后残留计数,下次 None 首轮就误发)。
                    self.fg_missing.remove(&obs.tab_id);
                }
            }
            if is_agy {
                // AGY 只进入运行事实和独立的 OSC 展示链路。这里不能从
                // 可见 TUI、旧 Agent 的缓存或可配置正则签发活动/空闲证明。
                self.states.remove(&obs.tab_id);
                self.stability.remove(&obs.tab_id);
                self.safety_activity.remove(&obs.tab_id);
                self.screen_observations.remove(&obs.tab_id);
                self.waiting_resize_gen.remove(&obs.tab_id);
                self.pattern_health.remove_tab(&obs.tab_id);
                continue;
            }
            // 状态栏解析(2026-09-20):前台白名单 agent 在屏即解析,
            // 与 waiting/busy/idle 判定正交(状态行在各态都在屏上)。
            // 值去重 —— 与上轮相同不发(画面静止期 context% 不变,
            // 工作中 context% 每次实际变化才推一条);首轮观察 / 解析
            // 恢复(None→Some)也发,让侧栏不必等下一次变化。
            //
            // pattern health(Task 5):同一轮把「状态栏区域是否在屏」
            // 「是否解析出字段」「idle/busy 是否命中」留给健康表 ——
            // 全部复用本次判定结果,不重复跑第二套正则口径。
            let mut idle_hit = false;
            let mut busy_hit = false;
            let mut status_parsed = false;
            let mut structural_dialog = false;
            // 同一帧只算一次输入区状态:Idle 事件 / ScreenObservation /
            // pattern health 共用同一口径(Empty 才算证明)。
            let mut input_state = InputState::Unknown;
            if let Some(agent) = &obs.agent_id {
                idle_hit = self.idle_matches(agent, &obs.frame);
                busy_hit = self.busy_matches(agent, &obs.frame);
                input_state = self.input_state(agent, &obs.frame);
                // 状态栏解析只做一次(StatusUpdate 与 pattern health 共用)。
                let status = self.parse_ui_status(agent, &obs.frame);
                status_parsed = status.is_some();
                // 独立结构证据(不依赖 interaction_patterns):waiting
                // 正则失配时仍能证明「这里确实有一张对话框」。
                structural_dialog = self.structural_dialog_present(agent, &obs.frame);
                match (self.last_status.get(&obs.tab_id), status) {
                    (Some(prev), Some(cur)) if *prev == cur => {} // 值不变不发
                    (prev, Some(cur)) if prev != Some(&cur) => {
                        self.last_status.insert(obs.tab_id.clone(), cur.clone());
                        events.push(InteractionEvent::StatusUpdate {
                            tab_id: obs.tab_id.clone(),
                            agent_id: agent.clone(),
                            status: cur,
                        });
                    }
                    // Some→None(状态行暂时滚出尾部):保留旧值不清 ——
                    // 与 fg 去抖同理,单帧解析失败不该闪没卡片状态行;
                    // 真退出走 Exited 路径清理。None→None 无动作。
                    _ => {}
                }
            }
            // waiting 判定:事件携带实时 excerpt 原文(展示/推送用),
            // 重发去抖用指纹(菜单解析结果优先,对旋转 Tip / spinner
            // 免疫;2026-09-29,P0 —— 此前 excerpt 原文即指纹,尾帧微变
            // 每轮都重发 Waiting、多补 host 回合刷屏)。
            // waiting 判定(Task 2):活动对话框区域确立才算等待;
            // 事件 excerpt 仍是实时 tail 原文(展示口径不变),重发去抖
            // 指纹只消费对话框区域正文。
            // 同一份对话框证据也喂给 pattern health(Waiting 命中),
            // 不重复解析区域。
            let dialog = obs
                .agent_id
                .as_ref()
                .and_then(|agent| self.active_dialog(agent, &obs.frame));
            let waiting_hit = match (&obs.agent_id, &dialog) {
                (Some(agent), Some(dialog)) => self.dialog_matches(agent, dialog),
                _ => false,
            };
            let waiting = match (&obs.agent_id, &dialog) {
                (Some(agent), Some(dialog)) => Some((
                    Self::excerpt(&obs.frame.tail(OBSERVATION_TAIL_LINES)),
                    self.waiting_fingerprint(agent, dialog),
                )),
                _ => None,
            };
            // v2.3.3 review R1:waiting 指纹的 resize 感知(见字段注释)。
            // 与 busy/idle 同口径 —— 基线轮(首轮)不算 resize。
            let waiting_resized = self
                .waiting_resize_gen
                .get(&obs.tab_id)
                .is_some_and(|g| *g != obs.resize_generation);
            self.waiting_resize_gen
                .insert(obs.tab_id.clone(), obs.resize_generation);
            let prev = self.states.get(&obs.tab_id).cloned().flatten();
            let is_waiting = waiting.is_some();
            // v2.3.3 review R2-3:本轮是否刚发生 Waiting→Resolved 迁移。
            // Waiting 期间 busy/idle 分支整体跳过,stability 的
            // last_resize_gen 冻结 —— 若长等待期间发生过 resize,Resolved
            // 当轮的真实活动(hash 变、gen ≠ 冻结值)会被误判为 resize
            // 重排轮,idle_armed/Busy 被抑制;「回答后只刷一屏随即静默」的
            // agent 会永久丢失该段的 armed。Resolved 轮视为新基线:
            // 强制 resized = false。
            let mut resolved_this_round = false;
            match (prev, waiting) {
                (None, Some((new_excerpt, new_fp))) => {
                    events.push(InteractionEvent::Waiting {
                        tab_id: obs.tab_id.clone(),
                        agent_id: obs.agent_id.clone().unwrap_or_default(),
                        excerpt: new_excerpt,
                    });
                    self.states.insert(obs.tab_id.clone(), Some(new_fp));
                }
                (Some(old_fp), Some((new_excerpt, new_fp))) if old_fp != new_fp => {
                    if waiting_resized {
                        // resize 重排轮:指纹变化可能全部来自布局变化(同一张
                        // 菜单换了行宽)不是新的等待 —— 更新指纹不重发,
                        // 否则一次窗口拖动会多补一次 host 回合。
                        self.states.insert(obs.tab_id.clone(), Some(new_fp));
                    } else {
                        events.push(InteractionEvent::Waiting {
                            tab_id: obs.tab_id.clone(),
                            agent_id: obs.agent_id.clone().unwrap_or_default(),
                            excerpt: new_excerpt,
                        });
                        self.states.insert(obs.tab_id.clone(), Some(new_fp));
                    }
                }
                (Some(_), None) => {
                    events.push(InteractionEvent::Resolved {
                        tab_id: obs.tab_id.clone(),
                    });
                    self.states.remove(&obs.tab_id);
                    resolved_this_round = true;
                }
                _ => {}
            }
            // coding 模式:busy→idle 检测。Waiting 中的 tab 不评估
            // (审批菜单也是静止画面,等待感知优先)。
            if !is_waiting {
                if let (Some(agent), false) = (
                    &obs.agent_id,
                    obs.frame.tail(OBSERVATION_TAIL_LINES).is_empty(),
                ) {
                    let hash = runtime_tail_fingerprint(&obs.frame.tail(OBSERVATION_TAIL_LINES));
                    // 先算匹配再借 entry,避免与 stability 的可变借用冲突
                    // 2026-09-01:busy_patterns 是否决项 —— kimi-code 后台
                    // 任务运行中(`[N tasks running]`)画面可长时间静止,
                    // 输入框常驻使 idle_patterns 恒命中,不否决会误报
                    // 「任务完成」(实测:推送 excerpt 里就带着该状态行)。
                    // Task 5:复用本轮已算好的 idle/busy 命中(同一正则口径)。
                    let tail_matches = idle_hit && !busy_hit;
                    // 2026-11-24(review 修复):输入区必须**证明为空**(同一
                    // 帧)——opencode 底边锚是前缀命中,输入框带草稿时
                    // idle regex 照常成立;旧「稳定 + idle + 无 busy」三重
                    // 条件会带着用户草稿发 Idle。与 ScreenObservation 的
                    // IdleCandidate 同一口径(均要求 InputState::Empty);
                    // Unknown(光标不在输入区)同样否决 —— 不确定不得当空闲。
                    // 2026-11-26:本轮输入区状态在循环顶部只算一次,pattern
                    // health 用的是同一份事实。
                    let input_empty = input_state == InputState::Empty;
                    // 与 tail_matches 同理先算(2026-09-17):Busy 携带的
                    // 开工摘要,避免与 entry 的可变借用冲突。
                    let busy_excerpt = self.activity_excerpt(agent, &obs.frame);
                    let entry = self.stability.entry(obs.tab_id.clone()).or_default();
                    if entry.instance_generation != obs.instance_generation
                        || entry.agent_id != obs.agent_id
                    {
                        *entry = Stability {
                            instance_generation: obs.instance_generation.clone(),
                            agent_id: obs.agent_id.clone(),
                            ..Default::default()
                        };
                    }
                    entry.last_observed_at = Some(std::time::Instant::now());
                    // 2026-09-17(E19):resize 代际变化 = 本轮 tail hash
                    // 变化可能全部来自 set_size 重排 + SIGWINCH 重绘
                    // (窗口拖动 / AgentsSidebar 开合),按静止处理 ——
                    // 详见模块头。代际每轮随观察更新。Resolved 当轮
                    // (v2.3.3 review R2-3)强制不算 resize: Waiting 期间
                    // 本分支被跳过、代际冻结,Resolved 的代际差是冻结
                    // 期间攒下的,不是本轮重排。
                    let resized = !resolved_this_round
                        && entry
                            .last_resize_gen
                            .is_some_and(|prev| prev != obs.resize_generation);
                    entry.last_resize_gen = Some(obs.resize_generation);
                    if entry.tail_hash != hash || resized {
                        entry.tail_hash = hash;
                        entry.unchanged = 0;
                        if resized {
                            // resize 重排伪变化:只重置静止计数(新布局下的
                            // 画面需重新稳定 IDLE_THRESHOLD 轮才可报 Idle),
                            // 不置 idle_armed(不是新一轮活动)、不发 Busy
                            // (不是对方开工)。已知代价:与 resize 同轮发生
                            // 的真实内容变化被一并按静止处理,最迟下一轮
                            // (代际不再变)以普通内容变化识别,延迟 ≤1 轮。
                        } else {
                            entry.idle_armed = true; // 画面变了 = 新的一轮活动
                                                     // idle→busy 迁移:报过空闲之后画面再变 = 对方开始/
                                                     // 继续处理,发一次 Busy(持续 busy 中不再重复发)。
                                                     // 已知误报面:用户本人在该 tab 输入框打字也会让画面
                                                     // hash 变化 → 误发 Busy。idle 检测「用户盯着画面不动
                                                     // 会误报」是同一 tradeoff 的镜像,不能把 Busy 当
                                                     // 「真实开工」的可信信号。P0-1(2026-09-22,快速决策
                                                     // 层 Phase 0)起 Busy 在前端不再起 host 回合
                                                     // (codingMode.ts handleCodingInteraction 提前
                                                     // return),只做事实记录(活动锚点 / 侧栏状态),
                                                     // 误报代价降级为侧栏状态翻转,有界。
                            if entry.idle_reported {
                                entry.idle_reported = false;
                                events.push(InteractionEvent::Busy {
                                    tab_id: obs.tab_id.clone(),
                                    agent_id: agent.clone(),
                                    excerpt: busy_excerpt,
                                });
                            }
                        }
                    } else {
                        entry.unchanged = entry.unchanged.saturating_add(1);
                    }
                    if entry.idle_armed
                        && entry.unchanged >= IDLE_THRESHOLD
                        && tail_matches
                        && input_empty
                    {
                        entry.idle_armed = false; // 同一段空闲只报一次
                        entry.idle_reported = true; // 画面再变时报 Busy
                        events.push(InteractionEvent::Idle {
                            tab_id: obs.tab_id.clone(),
                            agent_id: agent.clone(),
                            excerpt: self.idle_excerpt(agent, &obs.frame),
                        });
                    }
                } else {
                    // 非白名单前台 / 无画面:无法判定,清掉稳定性轨迹
                    self.stability.remove(&obs.tab_id);
                }
            }
            // 本轮结构化屏幕观察(Task 3,2026-11-23 spec):独立于上面的
            // 事件状态机,只读证据(不改 AgentRunState / RuntimeIdleProof /
            // Busy 历史语义)。is_waiting 沿用本轮 waiting 判定结果。
            let observation = self.compute_screen_observation(obs, is_waiting);
            self.screen_observations
                .insert(obs.tab_id.clone(), observation);
            // pattern health(Task 5):同一轮的事实喂给有界健康表。
            // **未判定轮**(无前台识别 / 空帧)既不计也不清:瞬态 ps 采样
            // 失败不得打断已累计的 streak(review I3)。真实退出由下面的
            // AgentExited 清理、tab 消失由 retain_tabs 清理。
            if let (Some(agent), false) = (&obs.agent_id, obs.frame.text.is_empty()) {
                self.pattern_health.update(
                    &obs.tab_id,
                    agent,
                    obs.instance_generation.as_deref(),
                    &obs.frame,
                    PatternRoundFacts {
                        dialog_present: is_waiting,
                        structural_dialog,
                        waiting_hit,
                        idle_hit,
                        input_state,
                        busy_hit,
                        status_parsed,
                    },
                    round_now_ms,
                );
            }
        }
        // tab 消失(close 清理 history entry 后不再出现在观察里)→ resolved
        let observed: std::collections::HashSet<&str> =
            observations.iter().map(|o| o.tab_id.as_str()).collect();
        let gone: Vec<String> = self
            .states
            .iter()
            .filter(|(id, st)| st.is_some() && !observed.contains(id.as_str()))
            .map(|(id, _)| id.clone())
            .collect();
        for tab_id in gone {
            events.push(InteractionEvent::Resolved {
                tab_id: tab_id.clone(),
            });
            self.states.remove(&tab_id);
        }
        // stability 轨迹:所有本轮未观察到的 tab 都清——包括从未进过
        // Waiting 的(上面只覆盖 Waiting 过的),否则会无界堆积。
        let gone_stable: Vec<String> = self
            .stability
            .keys()
            .filter(|id| !observed.contains(id.as_str()))
            .cloned()
            .collect();
        for tab_id in gone_stable {
            self.stability.remove(&tab_id);
        }
        // v2.3.3 review R2-2:waiting_resize_gen 的插入面比 stability 宽
        // (纯 shell tab / 从未进 busy/idle 的 tab 也被插入代际)——借
        // stability 的 key 集清理会漏,per-tab 死数据无界堆积。按本 map
        // 自己的 key 集清所有本轮未观察到的 tab。
        let gone_waiting_gen: Vec<String> = self
            .waiting_resize_gen
            .keys()
            .filter(|id| !observed.contains(id.as_str()))
            .cloned()
            .collect();
        for tab_id in gone_waiting_gen {
            self.waiting_resize_gen.remove(&tab_id);
        }
        // 屏幕观察(2026-11-23 Task 3)同理:tab 消失只清轨迹,死数据
        // 无界堆积的防线与 waiting_resize_gen 同一口径。
        let gone_screen: Vec<String> = self
            .screen_observations
            .keys()
            .filter(|id| !observed.contains(id.as_str()))
            .cloned()
            .collect();
        for tab_id in gone_screen {
            self.screen_observations.remove(&tab_id);
        }
        // pattern health(Task 5):同一口径清理未观察 tab,防无界堆积。
        self.pattern_health.retain_tabs(&observed);
        // 前台 agent 跟踪(2026-08-21):tab 消失同样只清轨迹、不发
        // AgentExited —— tab 关闭时 chat 侧 pane 已从 store 移除,事件必被
        // 前端 tab-gone 闸丢弃,发了只是日志噪音;绑定残留由 closePane 的
        // 前端清理路径负责,不靠这条事件。
        let gone_fg: Vec<String> = self
            .foreground_agents
            .keys()
            .filter(|id| !observed.contains(id.as_str()))
            .cloned()
            .collect();
        for tab_id in gone_fg {
            self.foreground_agents.remove(&tab_id);
            self.fg_baselined.remove(&tab_id);
            // 去抖计数随轨迹一并清理(2026-08-21 review R1):tab 关闭后
            // 计数留驻只会成为死数据,tab 重建走新基线,不应继承旧计数。
            self.fg_missing.remove(&tab_id);
            // 状态栏缓存(2026-09-20)同理:tab 重建不继承旧 agent 状态。
            self.last_status.remove(&tab_id);
        }
        for event in &events {
            let (tab, state) = match event {
                InteractionEvent::Busy { tab_id, .. } => {
                    (tab_id, Some(SafetyObservationState::Busy))
                }
                InteractionEvent::Waiting { tab_id, .. } => {
                    (tab_id, Some(SafetyObservationState::Waiting))
                }
                InteractionEvent::Resolved { tab_id } => {
                    (tab_id, Some(SafetyObservationState::Resolved))
                }
                InteractionEvent::Idle { tab_id, .. }
                | InteractionEvent::AgentAppeared { tab_id, .. }
                | InteractionEvent::AgentExited { tab_id, .. } => (tab_id, None),
                InteractionEvent::StatusUpdate { .. } => continue,
            };
            if let Some(state) = state {
                if let Some(observation) = observations
                    .iter()
                    .find(|observation| &observation.tab_id == tab)
                {
                    if let Some(agent) = &observation.agent_id {
                        self.safety_activity.insert(
                            tab.clone(),
                            (
                                agent.clone(),
                                observation.instance_generation.clone(),
                                state,
                            ),
                        );
                    }
                }
            } else {
                self.safety_activity.remove(tab);
            }
        }
        self.safety_activity
            .retain(|tab, _| observed.contains(tab.as_str()));
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::catalog::load_catalog_from;

    const KIMI_APPROVAL: &str = "…\n  ▶ Run this command?\n\n   $ ls src\n\n   ▶ 1. Approve once\n     2. Approve for this session\n     3. Reject\n";
    const KIMI_IDLE: &str =
        "…\n ╭──────────╮\n │ >        │\n ╰──────────╯\n  deepseek-v4-flash thinking\n";

    #[test]
    fn agy_has_presence_but_no_screen_activity_or_idle_proof() {
        use crate::agents::catalog::ANTIGRAVITY_CLI_ID;
        let mut watcher = watcher();
        let first = obs("t1", Some(ANTIGRAVITY_CLI_ID), "Agy prompt");
        assert!(matches!(
            watcher.poll(std::slice::from_ref(&first)).as_slice(),
            [InteractionEvent::AgentAppeared { agent_id, .. }] if agent_id == ANTIGRAVITY_CLI_ID
        ));
        for round in 0..8 {
            let agy = obs(
                "t1",
                Some(ANTIGRAVITY_CLI_ID),
                if round % 2 == 0 {
                    "Waiting for approval"
                } else {
                    "All done"
                },
            );
            assert!(watcher.poll(std::slice::from_ref(&agy)).is_empty());
            assert!(watcher.runtime_idle_proof(&agy).is_none());
            assert!(watcher.safety_observation_state(&agy).is_none());
            assert_eq!(
                watcher.screen_activity("t1").activity,
                ScreenActivity::Unknown
            );
        }
        assert!(matches!(
            watcher.poll(&[obs("t1", None, "zsh prompt")]).as_slice(),
            [InteractionEvent::AgentExited { agent_id, .. }] if agent_id == ANTIGRAVITY_CLI_ID
        ));
    }

    #[test]
    fn runtime_idle_proof_has_bounded_observation_age() {
        let sampled_at = std::time::Instant::now();
        let proof = RuntimeIdleProof {
            agent_id: "claude-code".into(),
            instance_generation: "42:100".into(),
            tail_fingerprint: 0,
            resize_generation: 0,
            sampled_at,
            sample_seq: 1,
        };
        assert!(proof.is_fresh_at(sampled_at + std::time::Duration::from_secs(8)));
        assert!(
            !proof.is_fresh_at(sampled_at + std::time::Duration::from_secs(9)),
            "停止更新的watcher证明不能永久授权写入"
        );
    }

    /// Task 6N fix round 4:证明每次 poll 重新签发都拿到全局单调递增的
    /// `sample_seq` —— 验收链用它区分「探测前旧证明」与「探测后按当前帧
    /// 重签的新证明」(同指纹饱和重渲染下 timestamp/fingerprint 都不可
    /// 区分,唯一可靠的判据是签发序号)。逻辑身份(PartialEq)仍不含采样
    /// 序号:同帧重复观察是同一份证明(见下方 1000 轮不变断言)。
    #[test]
    fn runtime_idle_proof_sample_seq_increases_across_reissue() {
        let mut w = watcher();
        let frame = obs("p", Some("kimi-code"), KIMI_IDLE);
        for _ in 0..=IDLE_THRESHOLD {
            w.poll(std::slice::from_ref(&frame));
        }
        let first = w.runtime_idle_proof(&frame).expect("stable Idle has proof");
        let first_seq = first.sample_seq();
        for _ in 0..2 {
            w.poll(std::slice::from_ref(&frame));
            let reissued = w
                .runtime_idle_proof(&frame)
                .expect("proof reissued every poll");
            assert!(
                reissued.sample_seq() > first_seq,
                "每次重新签发必须换新单调序号(旧序号不能冒充探测后重签)"
            );
        }
        // 逻辑身份不变:同帧重复签发的证明 PartialEq 相等(下游
        // `runtime_idle_evidence_matches` 语义零变化)。
        let again = w.runtime_idle_proof(&frame).unwrap();
        assert_eq!(again, first);
    }

    #[test]
    fn runtime_proof_requires_stable_matching_instance_frame_and_resize() {
        let mut w = watcher();
        let mut frame = obs("p", Some("kimi-code"), KIMI_IDLE);
        assert!(w.runtime_idle_proof(&frame).is_none());
        for _ in 0..=IDLE_THRESHOLD {
            w.poll(std::slice::from_ref(&frame));
        }
        let proof = w.runtime_idle_proof(&frame).expect("stable Idle has proof");
        assert!(proof.matches("kimi-code", "1:1", KIMI_IDLE, 0));
        assert!(!proof.matches("kimi-code", "1:1", "changed\n│ > │", 0));
        frame.instance_generation = Some("1:2".into());
        w.poll(std::slice::from_ref(&frame));
        assert!(w.runtime_idle_proof(&frame).is_none());
        for _ in 0..=IDLE_THRESHOLD {
            w.poll(std::slice::from_ref(&frame));
        }
        assert!(w.runtime_idle_proof(&frame).is_some());
        // resize 轮:观察整体重建(frame 与代际同帧,不双作者)。
        frame = obs_gen("p", Some("kimi-code"), &format!("resized\n{KIMI_IDLE}"), 1);
        let events = w.poll(std::slice::from_ref(&frame));
        assert!(!events
            .iter()
            .any(|event| matches!(event, InteractionEvent::Busy { .. })));
        assert!(w.runtime_idle_proof(&frame).is_none());
        for _ in 0..=IDLE_THRESHOLD {
            w.poll(std::slice::from_ref(&frame));
        }
        let proof = w
            .runtime_idle_proof(&frame)
            .expect("resize restabilizes proof without another Idle edge");
        for _ in 0..1000 {
            w.poll(std::slice::from_ref(&frame));
        }
        assert_eq!(w.runtime_idle_proof(&frame), Some(proof));
        frame = obs_gen("p", Some("kimi-code"), &format!("resized\n{KIMI_IDLE}"), 2);
        w.poll(std::slice::from_ref(&frame));
        assert!(
            w.runtime_idle_proof(&frame).is_none(),
            "even identical resize tail must restabilize"
        );
        frame.instance_generation = None;
        assert!(w.runtime_idle_proof(&frame).is_none());
    }

    #[test]
    fn from_frame_keeps_frame_as_single_text_source() {
        // 构造唯一入口:legacy 尾部口径只由帧派生(tail() 现场取,不缓存
        // 第二份正文),帧内行坐标不折叠;代际从帧复制。
        let frame = crate::pty::screen_frame::ScreenFrame::for_test("top\n\n\n\n\nbottom", 3);
        let obs = TabObservation::from_frame(
            "t".into(),
            Some("kimi-code".into()),
            frame,
            Some("1:1".into()),
            None,
        );
        assert_eq!(obs.resize_generation, 3);
        assert_eq!(obs.frame.tail(OBSERVATION_TAIL_LINES), "top\n\nbottom");
        assert_eq!(obs.frame.text.split('\n').count(), 6, "帧行坐标不被折叠");
        assert_eq!(obs.frame.line(1), Some(""));
    }

    // ── Task 2(2026-11-23 spec):当前帧区域解析与活动对话框 ────────────
    // 结构化观察帧只消费**当前可见帧行**(不读 scrollback);waiting 判定
    // 要求「交互锚点 + 结构性证据 + 当前性(下方无更新的输入锚点)」,
    // 旧的「整段 tail 正则命中」把 assistant 行文与已关闭的历史对话框
    // 都误报成等待。以下测试先写,实现后 GREEN。

    /// 同一文本「Run this command?」出现在 assistant 行文(工作区)与
    /// 当前活动对话框(带编号选项)是两种语义:前者不能 waiting,后者
    /// 必须 waiting。旧实现对整段 tail 跑正则,两种形态都命中。
    #[test]
    fn dialog_requires_current_active_region() {
        let mut w = watcher();
        // 活动审批对话框:问题行 + 合法编号选项序列,下方没有输入框。
        let dialog_frame = "…\n  ▶ Run this command?\n\n   $ ls src\n\n   ▶ 1. Approve once\n     2. Approve for this session\n     3. Reject\n";
        let evts = w.poll(&[obs("t1", Some("kimi-code"), dialog_frame)]);
        assert!(
            matches!(&evts[..], [InteractionEvent::Waiting { tab_id, agent_id, .. }]
                if tab_id == "t1" && agent_id == "kimi-code"),
            "带编号选项的当前活动对话框必须 waiting: {evts:?}"
        );
        // assistant 行文:同样的「Run this command?」串,但只是输出内容,
        // 下方是当前输入框 + 可解析 footer(空闲画面)→ 不是等待。
        let prose_frame = "…\n  我建议先跑测试。Run this command?\n\n ╭──────────╮\n │ >        │\n ╰──────────╯\n K3 thinking: high  …/proj\n context: 0% (0/1M)";
        let mut w = watcher();
        let evts = drop_status(w.poll(&[obs("t1", Some("kimi-code"), prose_frame)]));
        assert!(
            evts.is_empty(),
            "assistant 行文里的同款问句不得触发 Waiting: {evts:?}"
        );
        // 区域级断言:prose 帧不得产出**活动**对话框;输入锚点与状态栏
        // 照常识别(当前性由输入锚点在正文下方确立)。
        let qa_frame = crate::pty::screen_frame::ScreenFrame::for_test(prose_frame, 0);
        assert!(
            w.active_dialog("kimi-code", &qa_frame).is_none(),
            "prose + 当前输入锚点 ⇒ 无活动对话框"
        );
        assert!(
            !w.waiting_region_unknown("kimi-code", &qa_frame),
            "prose + 当前输入锚点已证明空闲,不得误判为 waiting_region_unknown"
        );
        assert!(!w.busy_region_unknown("kimi-code", &qa_frame));
        let regions = w.regions("kimi-code", &qa_frame);
        assert!(regions.input.is_some(), "当前输入锚点必须识别: {regions:?}");
        assert!(
            regions.status_bar.is_some(),
            "底部状态栏必须识别: {regions:?}"
        );
        // 孤零零的同款问句(上下无任何结构且无输入锚点)必须保守拒放。
        let qa_bare = crate::pty::screen_frame::ScreenFrame::for_test("Run this command?", 0);
        assert!(w.regions("kimi-code", &qa_bare).dialog.is_none());
        assert!(w.active_dialog("kimi-code", &qa_bare).is_none());
        assert!(!w.is_waiting("kimi-code", &qa_bare));
        assert!(w.waiting_region_unknown("kimi-code", &qa_bare));
        // 真实活动对话框:由 is_waiting 拦截,不重复记为 region_unknown。
        let dialog_f = crate::pty::screen_frame::ScreenFrame::for_test(dialog_frame, 0);
        assert!(w.is_waiting("kimi-code", &dialog_f));
        assert!(!w.waiting_region_unknown("kimi-code", &dialog_f));
    }

    /// 已关闭的历史对话框(审批痕迹留在屏上)+ 当前输入框:不得 waiting,
    /// 也不得误触发 waiting_region_unknown / busy_region_unknown。
    /// 对话框**区域**仍被识别(供 busy 否决排除旧对话框内容),但
    /// active_dialog = None。
    #[test]
    fn closed_old_dialog_with_current_input_is_not_waiting() {
        let mut w = watcher();
        let qa_frame = "…\n  ▶ Run this command?\n\n   $ ls src\n\n   ▶ 1. Approve once\n     2. Approve for this session\n     3. Reject\n\n ╭──────────╮\n │ >        │\n ╰──────────╯\n  deepseek-v4-flash thinking\n";
        let evts = drop_status(w.poll(&[obs("t1", Some("kimi-code"), qa_frame)]));
        assert!(
            !evts
                .iter()
                .any(|e| matches!(e, InteractionEvent::Waiting { .. })),
            "已关闭的历史对话框 + 当前输入框不得触发 Waiting: {evts:?}"
        );
        let qa_f = crate::pty::screen_frame::ScreenFrame::for_test(qa_frame, 0);
        let regions = w.regions("kimi-code", &qa_f);
        let dialog = regions
            .dialog
            .expect("历史对话框块应被识别为区域(供 busy 否决排除)");
        let input = regions.input.expect("当前输入锚点");
        assert!(
            input.start_row >= dialog.end_row,
            "输入锚点位于对话框区域之下 = 已关闭: {regions:?}"
        );
        assert!(w.active_dialog("kimi-code", &qa_f).is_none());
        assert!(!w.is_waiting("kimi-code", &qa_f));
        assert!(!w.waiting_region_unknown("kimi-code", &qa_f));
        assert!(!w.has_busy_indicator("kimi-code", &qa_f));
        assert!(!w.busy_region_unknown("kimi-code", &qa_f));

        // 已关闭的历史对话框体内残留旧 busy 痕迹,下方是当前空闲输入锚点:
        // 不得被 busy_region_unknown 重匹配后误判繁忙。
        let closed_with_old_busy = "…\n  ▶ Run this command?\n\n   $ echo [1 task running]\n\n   ▶ 1. Approve once\n     2. Reject\n\n ╭──────────╮\n │ >        │\n ╰──────────╯\n K3 thinking: high  …/proj\n";
        let closed_f = crate::pty::screen_frame::ScreenFrame::for_test(closed_with_old_busy, 0);
        assert!(!w.is_waiting("kimi-code", &closed_f));
        assert!(!w.waiting_region_unknown("kimi-code", &closed_f));
        assert!(!w.has_busy_indicator("kimi-code", &closed_f));
        assert!(!w.busy_region_unknown("kimi-code", &closed_f));
        assert!(w.is_idle("kimi-code", &closed_f));

        // 对照:同一已关闭对话框之上或之外若真有当前 busy 指示,仍必须否决。
        let closed_plus_live_busy = "…\n  ▶ Run this command?\n\n   $ echo [1 task running]\n\n   ▶ 1. Approve once\n     2. Reject\n\n ╭──────────╮\n │ >        │\n ╰──────────╯\n K3 thinking: high  [goal ● active 12s]  …/proj\n";
        let live_busy_f = crate::pty::screen_frame::ScreenFrame::for_test(closed_plus_live_busy, 0);
        assert!(w.has_busy_indicator("kimi-code", &live_busy_f));
        assert!(!w.busy_region_unknown("kimi-code", &live_busy_f));
        assert!(!w.is_idle("kimi-code", &live_busy_f));
    }

    /// Kimi 问答面板:waiting 与 input 的区域区分 —— 问答期间输入框
    /// 消失(dialog Some / input None,判定 waiting);空闲帧输入框在、
    /// 无对话框(input Some / dialog None,不 waiting)。
    #[test]
    fn kimi_question_panel_regions_keep_waiting_and_input_distinct() {
        let w = watcher();
        let qa_frame = crate::pty::screen_frame::ScreenFrame::for_test(KIMI_QUESTION_REAL, 0);
        let regions = w.regions("kimi-code", &qa_frame);
        let dialog = regions.dialog.expect("问答面板 = 活动对话框区域");
        assert!(
            regions.input.is_none(),
            "问答期间输入框消失,不得伪造输入锚点: {regions:?}"
        );
        let status = regions.status_bar.expect("问答面板下方仍有状态行");
        assert!(
            dialog.end_row <= status.start_row,
            "对话框区域不得吞状态栏: {regions:?}"
        );
        assert!(w.active_dialog("kimi-code", &qa_frame).is_some());
        assert!(w.is_waiting("kimi-code", &qa_frame));
        assert_eq!(
            w.menu_options("kimi-code", &qa_frame),
            vec![
                MenuOption {
                    key: "1".into(),
                    label: "悬浮 rail + 抽屉 (Recommended)".into()
                },
                MenuOption {
                    key: "2".into(),
                    label: "内联常驻面板".into()
                },
                MenuOption {
                    key: "3".into(),
                    label: "仅 rail,不可展开".into()
                },
            ],
            "问答面板的 [N] 选项必须照常解析"
        );
        // 空闲帧:输入锚点在、无对话框。
        let qa_idle = crate::pty::screen_frame::ScreenFrame::for_test(KIMI_IDLE_REAL, 0);
        let idle_regions = w.regions("kimi-code", &qa_idle);
        assert!(idle_regions.dialog.is_none(), "空闲帧无对话框");
        assert!(idle_regions.input.is_some(), "空闲帧有输入锚点");
        assert!(!w.is_waiting("kimi-code", &qa_idle));
    }

    /// OpenCode 保守路径:帧里**没有**完整样式证据(for_test styles=None)
    /// 时,waiting 判定只沿 catalog 文本结构(锚点 + 面板结构 + 当前性),
    /// 不得凭背景样式猜焦点/对话框;⇆ 选择式面板不推断编号选项。
    #[test]
    fn opencode_dialog_uses_text_structure_without_styles() {
        let mut w = watcher();
        let evts = w.poll(&[obs("t1", Some("opencode"), OPENCODE_QUESTION)]);
        assert!(
            matches!(&evts[..], [InteractionEvent::Waiting { tab_id, agent_id, .. }]
                if tab_id == "t1" && agent_id == "opencode"),
            "无样式帧的 opencode 问答面板仍须沿文本结构检出 Waiting: {evts:?}"
        );
        let w = watcher();
        let qa_frame = crate::pty::screen_frame::ScreenFrame::for_test(OPENCODE_QUESTION, 0);
        assert!(
            w.menu_options("opencode", &qa_frame).is_empty(),
            "⇆ 选择式面板不得凭结构猜出编号选项"
        );
        assert!(w.active_dialog("opencode", &qa_frame).is_some());
        // 空闲帧(无样式)同样不得误判。
        let qa_idle = crate::pty::screen_frame::ScreenFrame::for_test(OPENCODE_IDLE_REAL, 0);
        assert!(w.active_dialog("opencode", &qa_idle).is_none());
        assert!(!w.is_waiting("opencode", &qa_idle));
    }

    /// 底部锚点区域:input 锚点(输入框行)、status_bar(footer 连续行)、
    /// workspace(上方正文),dialog = None。

    #[test]
    fn screen_observation_recognizes_current_draft_without_altering_idle_input_probe() {
        let cases = [
            ("kimi-code", " ╭──────────────────────────────────────────────────╮\n │ > visible draft                                    │\n ╰──────────────────────────────────────────────────╯\n  live-a thinking: high", 1, 18),
            ("claude-code", "────────────────────────────────────────────────────\n❯ visible draft\n────────────────────────────────────────────────────\n ⏵⏵ auto mode on", 1, 15),
            ("codex", "Some earlier output\n› visible draft\n\n  live-a · /work", 1, 15),
        ];
        let w = watcher();
        for (agent, text, row, col) in cases {
            let frame =
                crate::pty::screen_frame::ScreenFrame::for_test_with_cursor(text, 0, row, col);
            assert_eq!(w.input_state(agent, &frame), InputState::Unknown, "{agent}");
            let observation =
                TabObservation::from_frame("tab".into(), Some(agent.into()), frame, None, None);
            let screen = w.compute_screen_observation(&observation, false);
            assert_eq!(screen.input_state, InputState::NonEmpty, "{agent}");
            assert_ne!(screen.activity, ScreenActivity::IdleCandidate, "{agent}");
        }
    }

    #[test]
    fn screen_draft_accepts_claude_adjacent_caret_and_codex_display_name() {
        let w = watcher();
        for (agent, text, row, col) in [
            (
                "claude-code",
                "───────────────────────\n❯visible draft\n───────────────────────\n ⏸ manual mode on",
                1,
                14,
            ),
            (
                "codex",
                "Earlier output\n› visible draft\n\n  isolated mock (live-a) · /work",
                1,
                15,
            ),
        ] {
            let frame = ScreenFrame::for_test_with_cursor(text, 0, row, col);
            assert_eq!(w.input_state(agent, &frame), InputState::Unknown);
            assert_eq!(w.observed_single_line_draft_layout(agent, &frame), "recognized", "{agent}");
        }
    }

    #[test]
    fn codex_footer_warning_matches_current_draft_without_promoting_idle() {
        let w = watcher();
        for (tail, code) in [
            ("⚠ 1 warning · f2 to view", "recognized"),
            ("⚠ 2 warnings · f2 to view", "recognized"),
            ("⚠ 0 warning · f2 to view", "codex_footer_extra_row"),
            ("⚠ 5 · f2", "codex_footer_extra_row"),
            ("outside text", "codex_footer_extra_row"),
            ("one\ntwo", "codex_footer_multiple_rows"),
            (
                "⚠ 2 warnings · f2 to view\n› a newer input row",
                "codex_footer_multiple_rows",
            ),
        ] {
            let text = format!("› visible draft\n  display (model) · /work\n{tail}");
            let frame = ScreenFrame::for_test_with_cursor(&text, 0, 0, 15);
            assert_eq!(w.observed_single_line_draft_layout("codex", &frame), code);
            let observation =
                TabObservation::from_frame("tab".into(), Some("codex".into()), frame, None, None);
            assert_eq!(
                w.input_state("codex", &observation.frame),
                InputState::Unknown
            );
            let observed = w.compute_screen_observation(&observation, false);
            let expected = if code == "recognized" {
                InputState::NonEmpty
            } else {
                InputState::Unknown
            };
            assert_eq!(observed.input_state, expected);
            assert_ne!(observed.activity, ScreenActivity::IdleCandidate);
        }
    }

    #[test]
    fn codex_multi_footer_diagnostic_is_closed_and_does_not_promote_unknown() {
        let w = watcher();
        let warning = "⚠ 1 warning · f2 to view";
        let cases = [
            (format!("{warning}\n{warning}"), "codex_footer_two_warnings"),
            (
                format!("{warning}\nprivate arbitrary text"),
                "codex_footer_warning_then_other",
            ),
            (
                format!("› newer input\n{warning}"),
                "codex_footer_other_then_warning",
            ),
            (
                "private one\nprivate two".to_owned(),
                "codex_footer_two_other_rows",
            ),
            (
                format!("{warning}\n{warning}\nprivate third"),
                "codex_footer_three_or_more",
            ),
            (
                "⚠ 0 warning · f2 to view\n⚠ 1 · f2".to_owned(),
                "codex_footer_two_other_rows",
            ),
        ];
        for (tail, expected) in cases {
            let text = format!("› visible draft\n  display (model) · /work\n{tail}");
            let frame = ScreenFrame::for_test_with_cursor(&text, 0, 0, 15);
            assert_eq!(
                w.observed_single_line_draft_layout("codex", &frame),
                "codex_footer_multiple_rows"
            );
            assert_eq!(
                w.observed_codex_multiple_footer_diagnostic(&frame),
                Some(expected)
            );
            let obs =
                TabObservation::from_frame("tab".into(), Some("codex".into()), frame, None, None);
            assert_eq!(
                w.compute_screen_observation(&obs, false).input_state,
                InputState::Unknown
            );
        }
        for tail in ["", warning, "private one"] {
            let text = format!("› visible draft\n  display (model) · /work\n{tail}");
            let frame = ScreenFrame::for_test_with_cursor(&text, 0, 0, 15);
            assert_eq!(w.observed_codex_multiple_footer_diagnostic(&frame), None);
        }
    }

    #[test]
    fn codex_wrapped_status_line_with_optional_warning_matches_draft_and_rejects_spoofs() {
        let w = watcher();
        let warning = "                                   ⚠ 1 warning · f2 to view";
        for (cols, text) in [
            (
                53u16,
                format!("› visible draft\n \n  live-a default · /Users/x/.kaya/runs/1234/\n  home/work · g2-aaaa\n{warning}"),
            ),
            (
                60u16,
                format!("› visible draft\n \n  live-a default · ~/work ·\n  g2-0123456789abcdef0123456789abcdef\n{warning}"),
            ),
            (
                60u16,
                "› visible draft\n \n  live-a default · ~/work ·\n  g2-0123456789abcdef0123456789abcdef".to_owned(),
            ),
            // 实机 60 列: footer 已含两段 ` · ` 并在 `-` 断行，续行无 ` · `
            (
                60u16,
                format!("› visible draft\n \n  live-a default · ~/work · g2-\n  aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n{warning}"),
            ),
            // 实机 53 列: 长路径折成 3 行状态栏 + 底部 F2 warning
            (
                53u16,
                format!("› visible draft\n \n  live-a default · /private/var/folders/g7/\n  j8ld_1r91dzghj6y98b1cx080000gn/T/codex-w53-JUPOmV/\n  runs/1cda33080e69/50a093502c33/home/work · g2-…\n{warning}"),
            ),
            // `·` 落在续行开头且实际发生折行
            (
                60u16,
                format!("› visible draft\n \n  live-a default · ~/work\n  · g2-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n{warning}"),
            ),
        ] {
            let mut frame = ScreenFrame::for_test_with_cursor(&text, 0, 0, 15);
            frame.cols = cols;
            assert_eq!(
                w.observed_single_line_draft_layout("codex", &frame),
                "recognized",
                "cols={cols} text={text}"
            );
            let obs =
                TabObservation::from_frame("tab".into(), Some("codex".into()), frame, None, None);
            let observed = w.compute_screen_observation(&obs, false);
            assert_eq!(observed.input_state, InputState::NonEmpty);
            assert_ne!(observed.activity, ScreenActivity::IdleCandidate);
        }
        for (cols, text) in [
            (60u16, format!("› visible draft\n \n  live-a default · ~/work ·\n  › newer prompt\n{warning}")),
            (60u16, format!("› visible draft\n \n  live-a default · ~/work ·\nunindented line\n{warning}")),
            (60u16, format!("› visible draft\n \n  live-a default · ~/work ·\n\n  g2-0123456789abcdef0123456789abcdef\n{warning}")),
            (60u16, format!("› visible draft\n \n  live-a default · ~/work ·\n  line1\n  line2\n{warning}")),
            (80u16, format!("› visible draft\n \n  live-a default · ~/work\n  arbitrary text\n{warning}")),
            // 未折行的 3 段 footer 下方的任意缩进正文/提示必须拒绝
            (80u16, format!("› visible draft\n \n  live-a default · ~/work · title\n  arbitrary output\n{warning}")),
            (80u16, format!("› visible draft\n \n  live-a default · ~/work · title\n  Press Enter to confirm\n{warning}")),
            (80u16, format!("› visible draft\n \n  live-a default · ~/work · title\n  (y/n)\n{warning}")),
            // 未折行 footer 下方带 ` · ` 的提示行或右对齐提示必须拒绝
            (80u16, format!("› visible draft\n \n  live-a default · ~/work\n  Esc to cancel · Enter to confirm\n{warning}")),
            (80u16, format!("› visible draft\n \n  live-a default · ~/work\n                                   ctrl+c to cancel · f2\n{warning}")),
            // 各类选项/菜单/选择前缀必须拒绝（含窄列）
            (60u16, format!("› visible draft\n \n  live-a default · ~/work · g2-\n  1. Allow command\n{warning}")),
            (60u16, format!("› visible draft\n \n  live-a default · ~/work · g2-\n  1) Allow command\n{warning}")),
            (60u16, format!("› visible draft\n \n  live-a default · ~/work · g2-\n  [x] Confirm\n{warning}")),
            (60u16, format!("› visible draft\n \n  live-a default · ~/work · g2-\n  ▶ 1. Approve once\n{warning}")),
            (60u16, format!("› visible draft\n \n  live-a default · ~/work · g2-\n  > 1. Allow\n{warning}")),
            (60u16, format!("› visible draft\n \n  live-a default · ~/work · g2-\n  - [ ] Confirm\n{warning}")),
            (53u16, format!("› visible draft\n \n  live-a default · /a/\n  b/\n  c/\n  d · title\n{warning}")),
        ] {
            let mut frame = ScreenFrame::for_test_with_cursor(&text, 0, 0, 15);
            frame.cols = cols;
            assert_eq!(
                w.observed_single_line_draft_layout("codex", &frame),
                "codex_footer_multiple_rows",
                "cols={cols} text={text}"
            );
        }
    }

    #[test]
    fn screen_observation_keeps_other_or_ambiguous_draft_shapes_unknown() {
        let cases = [
            ("kimi-code", " ╭──────────────────╮\n │ > visible draft   │\n ╰──────────────────╯\nactive overlay\n  live-a thinking: high", 1, 18),
            ("kimi-code", " ╭──────────────────╮\n │ > visible draft   │\n ╰──────────────────╯\n  live-a thinking: high", 1, 17),
            ("claude-code", "Select an option\n❯ visible draft\n─────────────────\n ⏵⏵ auto mode on", 1, 15),
            ("claude-code", "───────────────\n❯ visible draft\n───────────────\nother text\n ⏵⏵ auto mode on", 1, 15),
            ("codex", "› visible draft\n› Ask Codex to do anything\n  live-a · /work", 0, 15),
            ("codex", "› Ask Codex to do anything\n  live-a · /work", 0, 26),
            ("codex", "› 汉语\n  live-a · /work", 0, 6),
            ("opencode", "› visible draft\n  live-a · /work", 0, 15),
        ];
        let w = watcher();
        for (agent, text, row, col) in cases {
            let frame =
                crate::pty::screen_frame::ScreenFrame::for_test_with_cursor(text, 0, row, col);
            let expected = w.input_state(agent, &frame);
            let observation =
                TabObservation::from_frame("tab".into(), Some(agent.into()), frame, None, None);
            assert_eq!(
                w.compute_screen_observation(&observation, false)
                    .input_state,
                expected,
                "{agent}"
            );
        }
    }

    #[test]
    fn regions_identify_input_status_and_workspace() {
        let w = watcher();
        let qa_frame = crate::pty::screen_frame::ScreenFrame::for_test(KIMI_IDLE_TASKS_RUNNING, 0);
        let regions = w.regions("kimi-code", &qa_frame);
        let input = regions.input.expect("输入框行");
        assert_eq!(
            qa_frame.line(input.start_row),
            Some("│ >                                                                        │")
        );
        let status = regions.status_bar.expect("footer 两行");
        assert_eq!(status.end_row - status.start_row, 2);
        assert_eq!(
            qa_frame.line(status.start_row),
            Some("auto K3 thinking: high  [2 tasks running]  …/proj")
        );
        assert!(regions.workspace.end_row <= input.start_row);
        assert!(regions.dialog.is_none());
    }

    /// 折行真实网格帧走 from_frame → poll:审批对话框照常检出 Waiting
    /// (waiting 指纹消费 contents 口径 tail,折行不分裂指纹)。
    #[test]
    fn wrapped_real_frame_feeds_waiting_path() {
        let mut grid = crate::pty::screen::ScreenGrid::new(12, 24);
        grid.feed(b"\x1b[1;1HAAAAAAAAAAAAAAAAAAAAAAAAAAAA");
        grid.feed(b"\x1b[3;1H  Run this command?");
        grid.feed(b"\x1b[5;1H   1. Approve once");
        grid.feed(b"\x1b[6;1H   2. Reject");
        let qa_frame = grid.observation_frame(std::time::Instant::now());
        assert_eq!(qa_frame.line(0), Some("AAAAAAAAAAAAAAAAAAAAAAAA"));
        assert_eq!(qa_frame.line(1), Some("AAAA"));
        let obs = TabObservation::from_frame(
            "t1".into(),
            Some("kimi-code".into()),
            qa_frame,
            Some("1:1".into()),
            None,
        );
        let mut w = watcher();
        let evts = w.poll(std::slice::from_ref(&obs));
        assert!(
            matches!(&evts[..], [InteractionEvent::Waiting { .. }]),
            "折行帧上的审批对话框必须检出 Waiting: {evts:?}"
        );
        assert!(
            w.poll(std::slice::from_ref(&obs)).is_empty(),
            "同一等待指纹(折行不分裂)不得重发"
        );
    }

    /// 两个不同请求在同一 poll 序列里直接切换(中间无 Resolved 帧):
    /// 指纹不同必须发第二个 Waiting,不得被去抖吞掉。
    #[test]
    fn two_different_requests_without_intermediate_resolved_reemit_waiting() {
        let mut w = watcher();
        let first =
            "…\n  ▶ Run this command?\n\n   $ ls src\n\n   ▶ 1. Approve once\n     2. Reject\n";
        let second =
            "…\n  ▶ Delete this file?\n\n   $ rm x\n\n   ▶ 1. Approve once\n     2. Reject\n";
        let evts = w.poll(&[obs("t1", Some("kimi-code"), first)]);
        assert_eq!(evts.len(), 1, "首个请求照常发 Waiting");
        let evts = w.poll(&[obs("t1", Some("kimi-code"), second)]);
        assert_eq!(
            evts.len(),
            1,
            "不同请求(问题行 + 预览均不同)不得因中间无 Resolved 被吞: {evts:?}"
        );
    }

    // ── Task 3(2026-11-23 spec):输入区为空、busy veto 与保守 idle_candidate ──
    // ScreenObservation 是独立的只读屏幕证据:IdleCandidate 必须同时满足
    // 「非 resize 真实变化 + 连续稳定帧 + idle 锚点 + 输入区证明为空 +
    // 无 busy veto + 无活动对话框」;任一条件不成立一律 Unknown,
    // 不得拿「稳定帧 + idle regex」冒充空闲。AgentRunState /
    // RuntimeIdleProof / Busy 历史的写入语义不在本组测试中改变。

    /// 夹具:光标落在指定行的观察(输入区证明需要光标证据)。
    fn obs_cursor(tab: &str, agent: Option<&str>, text: &str, cursor_row: u16) -> TabObservation {
        TabObservation::from_frame(
            tab.into(),
            agent.map(Into::into),
            crate::pty::screen_frame::ScreenFrame::for_test_with_cursor(text, 0, cursor_row, 4),
            Some("1:1".into()),
            None,
        )
    }

    /// 夹具:带 resize 代际 + 光标行。
    fn obs_gen_cursor(
        tab: &str,
        agent: Option<&str>,
        text: &str,
        gen: u64,
        cursor_row: u16,
    ) -> TabObservation {
        TabObservation::from_frame(
            tab.into(),
            agent.map(Into::into),
            crate::pty::screen_frame::ScreenFrame::for_test_with_cursor(text, gen, cursor_row, 4),
            Some("1:1".into()),
            None,
        )
    }

    /// 稳定 10 秒 + idle 锚点常驻,但输入框里**有已输入文本**:旧「稳定帧 +
    /// idle regex」口径不检查输入区内容;Task 3 起肉眼可见的非空输入 =
    /// NonEmpty,screen activity 不得为 IdleCandidate。
    #[test]
    fn idle_requires_proven_empty_input() {
        let mut w = watcher();
        // opencode 底边锚 `(?m)^\s*╹▀` 是前缀命中:输入行带正文时锚点仍在,
        // 旧口径 idle_matches 依然成立 —— 这正是需要输入区证明的形态。
        let typed = "…\n╹▀ typed draft";
        for _ in 0..=IDLE_THRESHOLD {
            w.poll(&[obs_cursor("t1", Some("opencode"), typed, 1)]);
        }
        let seen = w.screen_activity("t1");
        assert_eq!(
            seen.input_state,
            InputState::NonEmpty,
            "锚点行提示符后的可见正文必须判 NonEmpty: {seen:?}"
        );
        assert_ne!(
            seen.activity,
            crate::agents::state_projection::ScreenActivity::IdleCandidate,
            "输入区非空时稳定画面不得冒充空闲候选: {seen:?}"
        );
    }

    /// idle 锚点命中、画面稳定,但光标不在输入锚点行(光标在帧顶
    /// row 0,锚点在第 2 行):输入区状态 = Unknown,不得当 Empty,永不
    /// 成 IdleCandidate。
    #[test]
    fn idle_anchor_without_cursor_in_input_is_unknown() {
        let mut w = watcher();
        // 显式把光标放在 row 0(夹具默认会把光标放到锚点行,这里要的是
        // 「光标不在输入区」的形态)。
        let misplaced = TabObservation::from_frame(
            "t1".into(),
            Some("kimi-code".into()),
            crate::pty::screen_frame::ScreenFrame::for_test_with_cursor(KIMI_IDLE, 0, 0, 0),
            Some("1:1".into()),
            None,
        );
        for _ in 0..=IDLE_THRESHOLD {
            w.poll(std::slice::from_ref(&misplaced));
        }
        let seen = w.screen_activity("t1");
        assert_eq!(
            seen.input_state,
            InputState::Unknown,
            "光标不在输入锚点行 ⇒ 输入区不确定: {seen:?}"
        );
        assert_ne!(
            seen.activity,
            crate::agents::state_projection::ScreenActivity::IdleCandidate,
            "光标不确定的画面不得成 IdleCandidate: {seen:?}"
        );
    }

    /// 静态 busy 否决(如 kimi `[2 tasks running]` 常驻 footer):画面静止、
    /// 无真实帧变化 → 不是 Active;busy veto 压住 idle → 也不是
    /// IdleCandidate;一律 Unknown。
    #[test]
    fn static_busy_veto_without_change_is_not_active() {
        let mut w = watcher();
        for round in 0..=IDLE_THRESHOLD * 2 {
            let events = w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE_TASKS_RUNNING)]);
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, InteractionEvent::Idle { .. })),
                "busy 否决下不得发 Idle(第 {round} 轮): {events:?}"
            );
        }
        let seen = w.screen_activity("t1");
        assert_eq!(
            seen.activity,
            crate::agents::state_projection::ScreenActivity::Unknown,
            "静态 busy veto + 无帧变化 ⇒ Unknown(不是 Active): {seen:?}"
        );
    }

    /// 活动对话框在屏:screen activity = Waiting(等待优先于一切 idle 判定)。
    #[test]
    fn active_dialog_screen_activity_is_waiting() {
        let mut w = watcher();
        for _ in 0..=IDLE_THRESHOLD {
            let events = w.poll(&[obs("t1", Some("kimi-code"), KIMI_APPROVAL)]);
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, InteractionEvent::Waiting { .. }))
                    || w.screen_activity("t1").activity
                        == crate::agents::state_projection::ScreenActivity::Waiting,
                "审批对话框每轮都必须保持 Waiting 语义: {events:?}"
            );
        }
        assert_eq!(
            w.screen_activity("t1").activity,
            crate::agents::state_projection::ScreenActivity::Waiting
        );
    }

    /// 只有 resize 代际变化的「新布局」帧是伪变化:不置 Active、不置
    /// IdleCandidate;须等真实稳定后才重新成为 IdleCandidate。
    #[test]
    fn resize_only_frame_change_is_not_activity() {
        let mut w = watcher();
        for _ in 0..=IDLE_THRESHOLD {
            w.poll(&[obs_cursor("t1", Some("kimi-code"), KIMI_IDLE, 2)]);
        }
        assert_eq!(
            w.screen_activity("t1").activity,
            crate::agents::state_projection::ScreenActivity::IdleCandidate,
            "前置:稳定 + 空输入必须是 IdleCandidate"
        );
        // 同一画面换行宽重排(resize 代际 +1,fingerprint 随之变):
        // 与既有 busy/idle 口径一致按静止处理,不算活动。
        let resized = obs_gen_cursor(
            "t1",
            Some("kimi-code"),
            &format!("resized\n{KIMI_IDLE}"),
            1,
            3,
        );
        let events = w.poll(std::slice::from_ref(&resized));
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, InteractionEvent::Busy { .. })),
            "resize 伪变化不得发 Busy: {events:?}"
        );
        let seen = w.screen_activity("t1");
        assert_ne!(
            seen.activity,
            crate::agents::state_projection::ScreenActivity::Active,
            "resize 伪变化不得记成 Active: {seen:?}"
        );
        assert_ne!(
            seen.activity,
            crate::agents::state_projection::ScreenActivity::IdleCandidate,
            "resize 当轮静止计数清零,不得保持 IdleCandidate: {seen:?}"
        );
        assert_eq!(seen.resize_generation, 1);
    }

    /// 真正的 IdleCandidate:非 resize 变化后连续稳定帧 + idle 锚点 +
    /// 输入区证明为空 + 无 busy veto + 无活动对话框。legacy Idle 事件与
    /// RuntimeIdleProof 语义不变;用户再打字(真实变化)当轮翻 Active。
    #[test]
    fn stable_empty_input_after_activity_is_idle_candidate() {
        let mut w = watcher();
        let first = w.poll(&[obs_cursor("t1", Some("kimi-code"), KIMI_IDLE, 2)]);
        assert!(
            !first
                .iter()
                .any(|e| matches!(e, InteractionEvent::Idle { .. })),
            "首轮未稳定,不报 Idle: {first:?}"
        );
        assert_eq!(
            w.screen_activity("t1").activity,
            crate::agents::state_projection::ScreenActivity::Unknown
        );
        let mut idle_seen = false;
        for _ in 0..IDLE_THRESHOLD {
            let events = w.poll(&[obs_cursor("t1", Some("kimi-code"), KIMI_IDLE, 2)]);
            idle_seen |= events
                .iter()
                .any(|e| matches!(e, InteractionEvent::Idle { .. }));
        }
        assert!(idle_seen, "legacy Busy→Idle 事件语义不变");
        let seen = w.screen_activity("t1");
        assert_eq!(
            seen.activity,
            crate::agents::state_projection::ScreenActivity::IdleCandidate,
            "稳定 + 空输入 + 无否决 ⇒ IdleCandidate: {seen:?}"
        );
        assert_eq!(seen.input_state, InputState::Empty);
        // RuntimeIdleProof 语义不变:稳定空输入帧仍签发证明。
        let idle_obs = obs_cursor("t1", Some("kimi-code"), KIMI_IDLE, 2);
        assert!(w.runtime_idle_proof(&idle_obs).is_some());
        // 用户开始打字(输入行出现正文 = 真实非 resize 变化):当轮 Active。
        let typing = obs_cursor("t1", Some("kimi-code"), "…\n│ > hello  │\n", 1);
        let events = w.poll(std::slice::from_ref(&typing));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, InteractionEvent::Busy { .. })),
            "报过 Idle 后画面变化须照常发 Busy: {events:?}"
        );
        assert_eq!(
            w.screen_activity("t1").activity,
            crate::agents::state_projection::ScreenActivity::Active,
            "打字造成的真实帧变化当轮是 Active"
        );
    }

    /// 无帧 / 无前台 / 识别不确定:一律 Unknown,绝不产出 IdleCandidate;
    /// 从未观察过的 tab 返回缺省 Unknown 观察。
    #[test]
    fn missing_frame_or_foreground_is_unknown() {
        let mut w = watcher();
        // 纯 shell tab(无白名单前台 agent)。
        w.poll(&[obs("t1", None, "…\n│ > │\n")]);
        assert_eq!(
            w.screen_activity("t1").activity,
            crate::agents::state_projection::ScreenActivity::Unknown
        );
        // 空帧(快照缺失/TUI 无画面)。
        w.poll(&[obs("t2", Some("kimi-code"), "")]);
        assert_eq!(
            w.screen_activity("t2").activity,
            crate::agents::state_projection::ScreenActivity::Unknown
        );
        // 从未观察的 tab:缺省 = Unknown。
        assert_eq!(
            w.screen_activity("never-polled").activity,
            crate::agents::state_projection::ScreenActivity::Unknown
        );
    }

    /// 识别不确定(fg_unknown)轮:poll 整轮跳过该 tab,已存的屏幕观察
    /// 必须清除 —— 旧实例/不确定身份的画面不得继续当当前证据。
    #[test]
    fn unknown_foreground_round_clears_screen_observation() {
        let mut w = watcher();
        for _ in 0..=IDLE_THRESHOLD {
            w.poll(&[obs_cursor("t1", Some("kimi-code"), KIMI_IDLE, 2)]);
        }
        assert_eq!(
            w.screen_activity("t1").activity,
            crate::agents::state_projection::ScreenActivity::IdleCandidate
        );
        w.poll(&[obs_unknown("t1")]);
        assert_eq!(
            w.screen_activity("t1").activity,
            crate::agents::state_projection::ScreenActivity::Unknown,
            "fg_unknown 轮必须清除已存屏幕观察"
        );
    }

    // ── Review 修复(2026-11-24):legacy Idle 事件同样要求输入区证明为空 ──
    // opencode 的底边锚 `(?m)^\s*╹▀` 是前缀命中:输入框里有草稿时 idle
    // 正则照常命中,「稳定帧 + idle regex + 无 busy」的旧三重条件会带着
    // 用户草稿发 Idle。Idle 事件必须与 ScreenObservation 同一口径:
    // 输入区证明为空(同一帧),否则一律不发。

    /// 输入框带可见草稿(opencode ask 行 `Ask anything… "draft"`)且画面
    /// 稳定:legacy Idle 事件**不得**发射,RuntimeIdleProof 同样不得签发。
    #[test]
    fn idle_event_requires_proven_empty_input() {
        let mut w = watcher();
        // OPENCODE_STATUS_REAL:光标在 ask 行(草稿行),底边锚在其下。
        let draft = obs_cursor("t1", Some("opencode"), OPENCODE_STATUS_REAL, 1);
        for _ in 0..=IDLE_THRESHOLD + 2 {
            let events = w.poll(std::slice::from_ref(&draft));
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, InteractionEvent::Idle { .. })),
                "输入框带草稿时不得发 Idle: {events:?}"
            );
        }
        assert_eq!(
            w.screen_activity("t1").activity,
            crate::agents::state_projection::ScreenActivity::Unknown
        );
        assert!(
            w.runtime_idle_proof(&draft).is_none(),
            "草稿帧不得签发空闲证明"
        );
    }

    /// idle 锚点命中、画面稳定,但光标不在输入区(for_test 光标 (0,0),
    /// 锚点在第 2 行):输入区状态 Unknown —— legacy Idle 事件同样不得发。
    #[test]
    fn idle_event_unknown_input_cursor_emits_nothing() {
        let mut w = watcher();
        // 显式把光标放在 row 0(夹具默认会把光标放到锚点行,这里要的是
        // 「光标不在输入区」的形态)。
        let misplaced = TabObservation::from_frame(
            "t1".into(),
            Some("kimi-code".into()),
            crate::pty::screen_frame::ScreenFrame::for_test_with_cursor(KIMI_IDLE, 0, 0, 0),
            Some("1:1".into()),
            None,
        );
        for _ in 0..=IDLE_THRESHOLD + 2 {
            let events = w.poll(std::slice::from_ref(&misplaced));
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, InteractionEvent::Idle { .. })),
                "光标不在输入区时不得发 Idle: {events:?}"
            );
        }
        assert_eq!(w.screen_activity("t1").input_state, InputState::Unknown);
    }

    /// opencode 2026-08-21 真实捕获帧:idle_patterns 同时命中输入框底边
    /// `╹▀`(row 4)与 footer 提示 `ctrl+p commands`(row 5)——锚点必须
    /// 选**光标最近**的底边行(row 4),而不是 rposition 的 footer。
    /// 但这帧的消息区(`┃  hi`)与输入框同属一个 ┃ 行块、无结构分界:
    /// 盒区内存在光标之上的实质行,归属不可证 —— **诚实的判定是
    /// Unknown,不是 Empty**(N1:不制造 Idle)。Empty 只在盒区有边界
    /// 证据时才可声称(见 `opencode_bounded_box_input_state_empty`)。
    #[test]
    fn opencode_real_idle_frame_input_state_honest_unknown() {
        let w = watcher();
        let frame = crate::pty::screen_frame::ScreenFrame::for_test_with_cursor(
            OPENCODE_IDLE_REAL,
            0,
            3,
            4,
        );
        assert_eq!(
            w.input_state("opencode", &frame),
            InputState::Unknown,
            "消息区与输入框同块的真实帧:Empty 不可证 ⇒ Unknown"
        );
        // 锚点必须是底边行(row 4)而不是 footer(row 5)。
        let lines: Vec<&str> = frame.text.lines().collect();
        let anchor = w
            .regions("opencode", &frame)
            .input
            .expect("opencode 输入锚点");
        assert!(
            anchor.start_row == 4 && lines[4].starts_with("  ╹▀"),
            "锚点必须落在输入框底边而非 footer 提示: {anchor:?} / {:?}",
            lines.get(anchor.start_row as usize),
        );
    }

    /// opencode 带草稿真实帧(OPENCODE_STATUS_REAL,ask 行有引号草稿):
    /// 光标在草稿行,框内有实质正文 ⇒ NonEmpty。
    #[test]
    fn opencode_typed_draft_input_state_nonempty() {
        let w = watcher();
        let frame = crate::pty::screen_frame::ScreenFrame::for_test_with_cursor(
            OPENCODE_STATUS_REAL,
            0,
            1,
            46,
        );
        assert_eq!(
            w.input_state("opencode", &frame),
            InputState::NonEmpty,
            "ask 行带可见草稿必须判 NonEmpty"
        );
        // 光标上移到底边行之外的框顶也不改变判定(草稿仍在框内)。
        let top = crate::pty::screen_frame::ScreenFrame::for_test_with_cursor(
            OPENCODE_STATUS_REAL,
            0,
            0,
            0,
        );
        assert_eq!(
            w.input_state("opencode", &top),
            InputState::NonEmpty,
            "光标在框顶时框内草稿仍必须判 NonEmpty"
        );
    }

    // ── Review N1(2026-11-24 第三轮):盒区归属的诚实语义 ──────────────
    // 向上扫描不得以「空行」为界 —— 空行之上可能还有草稿;消息区正文与
    // 框内草稿若无法靠结构证据区分,一律 Unknown,绝不制造 Empty/Idle。
    // 状态豁免只给「状态槽」(紧邻底边的唯一一条结构锚定行),形似状态
    // 行的用户草稿不得被漂白。

    /// 有框区边界的 opencode 空闲帧(消息区与输入框之间有非框线分隔行,
    /// 盒区 = 分隔行之下的 ┃ 行块):光标在框内空白内容行、状态行在状态
    /// 槽 ⇒ Empty。这是不靠「光标压在 footer/底边上」能拿到的最大证明。
    const OPENCODE_IDLE_BOUNDED: &str = "  ┃  hi\n\n  ┃\n  ┃  Build · DeepSeek V4 Flash (2x usage)\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n   /Users/example/Downloads/github/example-project    8.5K (1%) · $0.00  ctrl+p commands";

    #[test]
    fn opencode_bounded_box_input_state_empty() {
        let w = watcher();
        let frame = crate::pty::screen_frame::ScreenFrame::for_test_with_cursor(
            OPENCODE_IDLE_BOUNDED,
            0,
            2,
            4,
        );
        assert_eq!(
            w.input_state("opencode", &frame),
            InputState::Empty,
            "盒区边界内、状态槽之下无实质行 ⇒ Empty"
        );
    }

    /// 光标**之上**、隔着空白行的草稿(多行草稿 + 回车,光标落在草稿
    /// 下方的空行):旧实现在向上扫描遇空行即止,漏看草稿 → 假 Empty →
    /// 假 Idle。必须判 Unknown(盒内草稿还是消息正文无法区分),且稳定
    /// 轮内不得发 Idle 事件、不得签发证明。
    #[test]
    fn opencode_above_cursor_draft_with_blank_separator_never_idles() {
        let draft_above = "  ┃  draft above caret\n  ┃\n  ┃\n  ┃  Build · DeepSeek V4 Flash (2x usage)\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n   /Users/example/Downloads/github/example-project    8.5K (1%) · $0.00  ctrl+p commands";
        let w = watcher();
        let frame =
            crate::pty::screen_frame::ScreenFrame::for_test_with_cursor(draft_above, 0, 2, 4);
        assert_eq!(
            w.input_state("opencode", &frame),
            InputState::Unknown,
            "光标之上隔空白行的草稿:归属不可证 ⇒ Unknown(不得当 Empty)"
        );
        let mut w = watcher();
        let obs = obs_cursor("t1", Some("opencode"), draft_above, 2);
        for _ in 0..=IDLE_THRESHOLD + 2 {
            let events = w.poll(std::slice::from_ref(&obs));
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, InteractionEvent::Idle { .. })),
                "隔空白行的上方草稿帧不得发 Idle: {events:?}"
            );
        }
        assert_eq!(
            w.screen_activity("t1").activity,
            crate::agents::state_projection::ScreenActivity::Unknown
        );
        assert!(w.runtime_idle_proof(&obs).is_none());
    }

    /// 盒区上界终止:底边之上的 ┃ 行块之上出现**非框线行**(消息区正文)
    /// 时,向上扫描必须停在那里 —— 消息内容不是草稿,不得否决 Empty。
    #[test]
    fn opencode_box_boundary_terminates_upward_scan() {
        let bounded = "last message without border\n  ┃\n  ┃  Build · DeepSeek V4 Flash (2x usage)\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n   /Users/example/Downloads/github/example-project    8.5K (1%) · $0.00  ctrl+p commands";
        let w = watcher();
        let frame = crate::pty::screen_frame::ScreenFrame::for_test_with_cursor(bounded, 0, 1, 4);
        assert_eq!(
            w.input_state("opencode", &frame),
            InputState::Empty,
            "盒区之上(非框线行之外)的消息正文不得参与输入区判定"
        );
    }

    /// 折行回归(2026-11-25 review):输入证明帧必须逐屏幕行取正文。
    /// 框上方一行软折行时,`contents()` 口径会把两行并成一行,光标行号
    /// 与正文行错位 —— 派发 / 空闲闸读到的输入区不是光标所在那一行。
    /// 用真实网格锁定:同一份 `input_snapshot` 判 NonEmpty(草稿) /
    /// Empty(空框);`contents()` 快照组装的帧绝不冒充 Empty。
    #[test]
    fn wrapped_output_above_boxed_input_keeps_gate_coordinates() {
        use crate::pty::screen::ScreenGrid;
        use crate::pty::screen_frame::ScreenFrame;

        fn grid_with(input_row: &str) -> ScreenGrid {
            let mut grid = ScreenGrid::new(14, 24);
            // 40 列正文在 24 列宽里软折行 → 屏幕行 0 / 1。
            grid.feed(b"\x1b[1;1HABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcd");
            grid.feed(format!("\x1b[3;1H{input_row}").as_bytes());
            grid.feed("\x1b[4;1H  ┃".as_bytes());
            grid.feed("\x1b[5;1H  ┃  Build · DeepSeek V4 Flash (2x usage)".as_bytes());
            grid.feed("\x1b[6;1H  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀".as_bytes());
            grid.feed("\x1b[7;1H   /proj    8.5K (1%)  ctrl+p commands".as_bytes());
            // 光标落在框内输入行(0 起 row 2),提示符之后。
            grid.feed("\x1b[3;5H".as_bytes());
            grid
        }

        let w = watcher();
        let mut draft = grid_with("  ┃  typed draft");
        let coherent = ScreenFrame::from_snapshot(
            &draft.input_snapshot(),
            draft.resize_generation(),
            std::time::Instant::now(),
        );
        assert_eq!(
            w.input_state("opencode", &coherent),
            InputState::NonEmpty,
            "逐行帧必须看到光标行上的草稿"
        );
        // 旧口径:contents() 合并折行后行号错位 —— 不得把草稿帧判成 Empty。
        let mismatched = ScreenFrame::from_snapshot(
            &draft.snapshot(),
            draft.resize_generation(),
            std::time::Instant::now(),
        );
        assert_ne!(
            w.input_state("opencode", &mismatched),
            InputState::Empty,
            "错位帧绝不能制造 Empty 的写入许可"
        );

        let mut empty = grid_with("  ┃");
        let raw = empty.input_snapshot();
        let coherent =
            ScreenFrame::from_snapshot(&raw, empty.resize_generation(), std::time::Instant::now());
        assert_eq!(
            w.input_state("opencode", &coherent),
            InputState::Empty,
            "空框 + 上方折行仍能按光标行证明 Empty"
        );
        let baseline = crate::pty::pending_input::EmptyInputBaseline::capture("opencode", &raw)
            .expect("coherent empty box must yield an input baseline");
        assert!(baseline.unchanged(&raw));
    }

    /// 状态豁免收窄:用户键入的「形似状态行」草稿(如 `Build · rm -rf /`)
    /// 位于状态槽**之外**时,即使与 status_patterns 逐字匹配也不得被
    /// 漂白成 Empty —— 光标之下判 NonEmpty,稳定轮内不得发 Idle。
    #[test]
    fn opencode_status_shaped_draft_is_not_exempted() {
        let shaped = "  ┃\n  ┃  Build · user typed this draft\n  ┃\n  ┃  Build · DeepSeek V4 Flash (2x usage)\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n   /Users/example/Downloads/github/example-project    8.5K (1%) · $0.00  ctrl+p commands";
        let w = watcher();
        let frame = crate::pty::screen_frame::ScreenFrame::for_test_with_cursor(shaped, 0, 0, 4);
        assert_eq!(
            w.input_state("opencode", &frame),
            InputState::NonEmpty,
            "状态槽之外形似状态行的草稿不得豁免 ⇒ NonEmpty"
        );
        let mut w = watcher();
        let obs = obs_cursor("t1", Some("opencode"), shaped, 0);
        for _ in 0..=IDLE_THRESHOLD + 2 {
            let events = w.poll(std::slice::from_ref(&obs));
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, InteractionEvent::Idle { .. })),
                "状态形草稿帧不得发 Idle: {events:?}"
            );
        }
    }

    /// 测试夹具:tail 文本 → 观察帧(代际 0;夹具不建模折行,逐行与
    /// contents 口径同值)。watcher 的帧级判定一律经帧表达,不双作者。
    fn framed(tail: impl AsRef<str>) -> crate::pty::screen_frame::ScreenFrame {
        crate::pty::screen_frame::ScreenFrame::for_test(tail.as_ref(), 0)
    }

    fn watcher() -> InteractionWatcher {
        let (w, warnings) = InteractionWatcher::new(&load_catalog_from(None));
        assert!(
            warnings.is_empty(),
            "内置 catalog 的模式必须全部合法: {warnings:?}"
        );
        w
    }

    fn obs(tab: &str, agent: Option<&str>, tail: &str) -> TabObservation {
        // 既有用例不涉及 resize:恒等代际 0 = 退化为纯 hash 判定的旧行为。
        obs_gen(tab, agent, tail, 0)
    }

    /// 夹具光标行(2026-11-24 review 修复):把光标放到该 agent 的真实
    /// 输入区,让旧夹具的空闲帧具备光标证据 —— Idle 事件与
    /// ScreenObservation 自 2026-11-24 起要求输入区证明,光标 (0,0) 的
    /// 夹具永远判 Unknown,全部旧用例会误失败。单命中 agent 的光标 = 锚
    /// 点行(输入框行);多命中(opencode 底边 + footer 提示)的光标 =
    /// 首个候选(输入框底边)的上一行 = 框内 —— **绝不放在 footer 提示
    /// 行上**:那是合成位置,不能用来声称 Empty(N2 真实光标位置是未决
    /// 验证项)。需要「光标不在输入区」的用例显式自行构造。
    fn fixture_cursor_row(agent: Option<&str>, text: &str) -> u16 {
        let Some(agent) = agent else { return 0 };
        let probe = watcher();
        let lines: Vec<&str> = text.lines().collect();
        match probe.idle_match_rows(agent, &lines).as_slice() {
            [] => 0,
            [only] => *only,
            [first, ..] => first.saturating_sub(1),
        }
    }

    fn obs_gen(tab: &str, agent: Option<&str>, tail: &str, gen: u64) -> TabObservation {
        // 夹具一律经 from_frame/for_test:正文只由帧表达,不双作者。
        TabObservation::from_frame(
            tab.into(),
            agent.map(Into::into),
            crate::pty::screen_frame::ScreenFrame::for_test_with_cursor(
                tail,
                gen,
                fixture_cursor_row(agent, tail),
                4,
            ),
            Some("1:1".into()),
            None,
        )
    }

    /// 识别不确定的观察(2026-10-01):agent_id 恒 None,reason 只在
    /// 日志侧有意义,watcher 行为与 token 无关,统一用最常见的那种。
    fn obs_unknown(tab: &str) -> TabObservation {
        TabObservation::from_frame(
            tab.into(),
            None,
            crate::pty::screen_frame::ScreenFrame::for_test("…\n│ > │\n", 0),
            None,
            Some(crate::agents::running::FgUnknown {
                pgid: Some(4242),
                reason: "pgid_not_in_ps",
            }),
        )
    }

    /// 2026-09-20:含状态行的帧首次解析会多带一条 StatusUpdate(与
    /// waiting/busy/idle 迁移正交);只关心状态迁移序列的断言统一经它
    /// 滤掉,StatusUpdate 自身行为由 status_* 专测覆盖。
    fn drop_status(evts: Vec<InteractionEvent>) -> Vec<InteractionEvent> {
        evts.into_iter()
            .filter(|e| !matches!(e, InteractionEvent::StatusUpdate { .. }))
            .collect()
    }

    #[test]
    fn idle_to_waiting_emits_once() {
        let mut w = watcher();
        let evts = w.poll(&[obs("t1", Some("kimi-code"), KIMI_APPROVAL)]);
        assert_eq!(evts.len(), 1);
        match &evts[0] {
            InteractionEvent::Waiting {
                tab_id,
                agent_id,
                excerpt,
            } => {
                assert_eq!(tab_id, "t1");
                assert_eq!(agent_id, "kimi-code");
                assert!(!excerpt.is_empty() && excerpt.len() <= 200);
            }
            _ => panic!("expected Waiting"),
        }
        // 同内容再 poll:不重复发
        assert!(w
            .poll(&[obs("t1", Some("kimi-code"), KIMI_APPROVAL)])
            .is_empty());
    }

    #[test]
    fn waiting_to_resolved_when_pattern_gone() {
        let mut w = watcher();
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_APPROVAL)]);
        // (KIMI_IDLE 帧状态行解析多带一条 StatusUpdate,滤掉)
        let evts = drop_status(w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE)]));
        assert!(matches!(&evts[..], [InteractionEvent::Resolved { tab_id }] if tab_id == "t1"));
    }

    #[test]
    fn excerpt_change_reemits_waiting() {
        let mut w = watcher();
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_APPROVAL)]);
        let other = "…\n  ▶ Run this command?\n\n   $ cargo test\n\n   ▶ 1. Approve once\n";
        let evts = w.poll(&[obs("t1", Some("kimi-code"), other)]);
        assert_eq!(evts.len(), 1, "prompt 内容变化 = 新的等待,重新通知");
    }

    #[test]
    fn excerpt_change_on_resize_round_does_not_reemit_waiting() {
        // v2.3.3 review R1:waiting 指纹(excerpt 文本)此前不感知 resize
        // —— resize 重排挂着的审批菜单(excerpt 随边框/行宽变化)会被
        // 当「新的等待」重发事件,多补一次 host 回合。与 busy/idle 的
        // E19 同口径:代际变化轮内 excerpt 变化只更新指纹不重发;
        // 代际落定后的真实内容变化照常重发。
        let mut w = watcher();
        w.poll(&[obs_gen("t1", Some("kimi-code"), KIMI_APPROVAL, 7)]);
        // 同一代际:真实内容变化 → 重发(既有语义不回退)
        let other = "…\n  ▶ Run this command?\n\n   $ cargo test\n\n   ▶ 1. Approve once\n";
        let evts = w.poll(&[obs_gen("t1", Some("kimi-code"), other, 7)]);
        assert_eq!(evts.len(), 1, "同代际内容变化仍 = 新的等待");
        // resize 轮:代际变化 + excerpt 变 → 不重发,指纹更新为新布局
        let relaid =
            "…\n  ▶ Run this command?\n\n   $ cargo test --workspace\n\n   ▶ 1. Approve once\n";
        let evts = w.poll(&[obs_gen("t1", Some("kimi-code"), relaid, 8)]);
        assert!(
            evts.is_empty(),
            "resize 重排轮的 excerpt 变化不得重发 Waiting: {evts:?}"
        );
        // 代际落定后的真实变化 → 正常重发(指纹已对齐新布局)
        let changed = "…\n  ▶ Proceed with merge?\n\n   $ git merge\n\n   ▶ 1. Yes\n";
        let evts = w.poll(&[obs_gen("t1", Some("kimi-code"), changed, 8)]);
        assert_eq!(evts.len(), 1, "落定后的真实变化照常重发");
    }

    // ─── 2026-09-29(静默协议 P0,spec §1.3):waiting 重发去抖 ─────────────
    // 指纹 = 菜单解析结果优先(问题行 + 选项列表),解析不到退回规范化
    // excerpt(剔除 `Tip:` 行与 spinner 帧字符)。旋转 Tip / spinner 帧
    // 等尾帧微变不再重发 Waiting(此前 excerpt 原文即指纹,审批卡挂着
    // 期间 Tip 每转一条就多补一次 host 回合刷屏)。

    /// 同一审批菜单 + 底部旋转 Tip 行的两帧(仅 Tip 文本与 spinner 帧不同)。
    const KIMI_APPROVAL_TIP_A: &str = "…\n  ▶ Run this command?\n\n   $ ls src\n\n   ▶ 1. Approve once\n     2. Approve for this session\n     3. Reject\n\n  ⠋ Tip: /compact 可压缩上下文\n";
    const KIMI_APPROVAL_TIP_B: &str = "…\n  ▶ Run this command?\n\n   $ ls src\n\n   ▶ 1. Approve once\n     2. Approve for this session\n     3. Reject\n\n  ⠙ Tip: 用 /agents 查看运行中实例\n";

    #[test]
    fn waiting_tip_rotation_and_spinner_frames_do_not_reemit() {
        let mut w = watcher();
        let evts = w.poll(&[obs("t1", Some("kimi-code"), KIMI_APPROVAL_TIP_A)]);
        assert_eq!(evts.len(), 1, "首次 waiting 照常发");
        // Tip 行换内容 + spinner 换帧:菜单(问题行 + 选项列表)没变 →
        // 指纹不变,不重发。
        assert!(
            w.poll(&[obs("t1", Some("kimi-code"), KIMI_APPROVAL_TIP_B)])
                .is_empty(),
            "仅 Tip 行旋转 / spinner 帧变化不得重发 Waiting"
        );
        // 事件 excerpt 仍是实时原文(含 Tip 行)—— 指纹去抖不影响展示。
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_APPROVAL_TIP_A)]);
        let evts = w.poll(&[obs("t1", Some("kimi-code"), KIMI_APPROVAL)]);
        assert!(evts.is_empty(), "Tip 行消失也不算新等待(菜单未变)");
    }

    #[test]
    fn waiting_options_change_reemits() {
        // 选项列表变化 = 新的等待,必须重发(去抖不能以牺牲真实变化为代价)。
        let mut w = watcher();
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_APPROVAL_TIP_A)]);
        let fewer =
            "…\n  ▶ Run this command?\n\n   $ ls src\n\n   ▶ 1. Approve once\n     2. Reject\n";
        let evts = w.poll(&[obs("t1", Some("kimi-code"), fewer)]);
        assert_eq!(evts.len(), 1, "选项列表变化必须重发 Waiting");
        // 问题行变化同样重发。
        let other_prompt =
            "…\n  ▶ Delete this file?\n\n   $ rm x\n\n   ▶ 1. Approve once\n     2. Reject\n";
        let evts = w.poll(&[obs("t1", Some("kimi-code"), other_prompt)]);
        assert_eq!(evts.len(), 1, "问题行变化必须重发 Waiting");
    }

    #[test]
    fn waiting_command_preview_change_reemits() {
        // 2026-09-29 复审 #2:问题行与选项列表相同、命令预览行不同 =
        // 新的等待,必须重发 —— 同一「Run this command?」菜单先后审批
        // 两条不同命令时,若两次切换落在同一 poll 窗口内(中间无
        // Resolved 帧),旧指纹(仅问题行+选项)会把第二次 Waiting 吞掉,
        // agent 永久静默等待。
        let mut w = watcher();
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_APPROVAL_TIP_A)]);
        let other_cmd =
            "…\n  ▶ Run this command?\n\n   $ rm -rf src\n\n   ▶ 1. Approve once\n     2. Approve for this session\n     3. Reject\n\n  ⠋ Tip: /compact 可压缩上下文\n";
        let evts = w.poll(&[obs("t1", Some("kimi-code"), other_cmd)]);
        assert_eq!(evts.len(), 1, "命令预览变化必须重发 Waiting");
    }

    #[test]
    fn waiting_long_preview_sharing_120_char_prefix_still_reemits() {
        // 2026-09-29 复审第二轮 #7:两条不同的长命令预览共享前 120 字符
        // 时,指纹附带截断前完整字符数 —— 不靠截断后内容也能区分,必须
        // 重发(否则宽终端上的长命令审批重蹈复审 #2 的吞等待)。
        let mk = |tail_part: &str| {
            // 预览行 = "$ " + 130 个 'a' + 差异尾巴(前 120 字符两条相同)。
            format!(
                "…\n  ▶ Run this command?\n\n   $ {}{tail_part}\n\n   ▶ 1. Approve once\n     2. Reject\n",
                "a".repeat(130)
            )
        };
        let mut w = watcher();
        let evts = w.poll(&[obs("t1", Some("kimi-code"), &mk("_path_A"))]);
        assert_eq!(evts.len(), 1, "首次 waiting 照常发");
        let evts = w.poll(&[obs("t1", Some("kimi-code"), &mk("_path_B_longer"))]);
        assert_eq!(
            evts.len(),
            1,
            "前 120 字符相同、之后不同的两条长命令预览必须靠全长区分重发"
        );
    }

    #[test]
    fn waiting_same_command_selection_move_does_not_reemit() {
        // 反向用例(复审 #2 配对):命令预览相同,仅菜单选中光标移动
        // (▶ 从选项 1 挪到选项 2)—— parse_option_line 剥选中符,指纹
        // 不变,不重发(用户方向键浏览选项不是新等待)。
        let mut w = watcher();
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_APPROVAL_TIP_A)]);
        let cursor_moved =
            "…\n  ▶ Run this command?\n\n   $ ls src\n\n     1. Approve once\n   ▶ 2. Approve for this session\n     3. Reject\n\n  ⠙ Tip: /compact 可压缩上下文\n";
        assert!(
            w.poll(&[obs("t1", Some("kimi-code"), cursor_moved)])
                .is_empty(),
            "同命令 + 仅选中光标移动不得重发 Waiting"
        );
    }

    #[test]
    fn waiting_fallback_normalized_excerpt_ignores_tip_and_spinner() {
        // 解析不到选项列表的画面(opencode 权限弹窗:⇆ 选择式非数字
        // 菜单,menu_options 解析为空,见 menu_options_parses_* 测试)
        // → 退回规范化 excerpt:剔除 Tip 行与 spinner 帧字符后相同即
        // 不重发。帧基于 OPENCODE_APPROVAL_REAL 实测形态,尾部追加旋转
        // Tip 行(spinner 帧字符开头,判定前先剥帧字符)。
        let frame_a = "…\n  △ Permission required\n  # Shell command\n  $ ls\n  Allow once   Allow always   Reject\n  ◐ Tip: Tab 可切换焦点\n";
        let frame_b = "…\n  △ Permission required\n  # Shell command\n  $ ls\n  Allow once   Allow always   Reject\n  ◓ Tip: esc 可关闭面板\n";
        let mut w = watcher();
        let evts = w.poll(&[obs("t1", Some("opencode"), frame_a)]);
        assert_eq!(evts.len(), 1, "首次 waiting 照常发");
        assert!(
            w.poll(&[obs("t1", Some("opencode"), frame_b)]).is_empty(),
            "兜底路径:仅 Tip/spinner 变化不得重发 Waiting"
        );
        // 兜底路径下真实内容变化仍重发。注意规范化 excerpt 与 excerpt()
        // 同口径只看尾部最后 3 个非空行 —— 变化须落在该窗口内(这里改
        // 命令行),窗口外的变化本就超出 excerpt 视野(旧行为同款限制,
        // 非本次引入)。
        let frame_c = "…\n  △ Permission required\n  # Shell command\n  $ ls -la\n  Allow once   Allow always   Reject\n  ◐ Tip: esc 可关闭面板\n";
        let evts = w.poll(&[obs("t1", Some("opencode"), frame_c)]);
        assert_eq!(evts.len(), 1, "兜底路径:实质内容变化必须重发");
    }

    #[test]
    fn resolved_round_after_waiting_resize_counts_as_activity() {
        // v2.3.3 review R2-3:Waiting 期间 busy/idle 分支整体跳过,stability
        // 的 last_resize_gen 冻结在进 Waiting 前的代际;冻结期间发生的
        // resize 攒下的「hash 变了 + 代际也变」若按 E19 口径当 resize 重排
        // 轮,Resolved 当轮的真实开工会被吞(不置 idle_armed、不发 Busy)——
        // 「回答后只刷一屏随即静默」的 agent 会永久丢失该段的 armed。
        // Resolved 当轮视为新基线,强制 resized = false。
        let mut w = watcher();
        // 先报出 Idle(idle_reported = true,Busy 迁移的前提)
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)]); // 基线
        for _ in 0..4 {
            w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE)]);
        }
        assert!(matches!(
            &w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE)])[..],
            [InteractionEvent::Idle { .. }]
        ));
        // 审批菜单 → Waiting
        let evts = w.poll(&[obs("t1", Some("kimi-code"), KIMI_APPROVAL)]);
        assert!(matches!(&evts[..], [InteractionEvent::Waiting { .. }]));
        // Waiting 期间 resize(代际 0→1,菜单随行宽重排):指纹更新、不重发
        let relaid = "…\n  ▶ Run this command?\n\n   $  ls src\n\n   ▶ 1. Approve once\n     2. Approve for this session\n     3. Reject\n";
        let evts = w.poll(&[obs_gen("t1", Some("kimi-code"), relaid, 1)]);
        assert!(
            evts.is_empty(),
            "Waiting 期间 resize 重排不得重发 Waiting: {evts:?}"
        );
        // Resolved(回答完回到干活画面,代际仍是 1):当轮必须按「非 resize
        // 轮」处理 —— hash 变化 = 真实活动,发 Resolved + Busy。
        let evts = w.poll(&[obs_gen("t1", Some("kimi-code"), KIMI_BUSY_A, 1)]);
        assert!(
            matches!(
                &evts[..],
                [
                    InteractionEvent::Resolved { tab_id },
                    InteractionEvent::Busy { tab_id: busy_tab, agent_id, .. },
                ] if tab_id == "t1" && busy_tab == "t1" && agent_id == "kimi-code"
            ),
            "Resolved 当轮的真实活动不得被当 resize 重排轮吞掉: {evts:?}"
        );
        // armed 未被破坏:画面稳定满阈值后 Idle 照常再报一次
        for _ in 0..4 {
            assert!(w
                .poll(&[obs_gen("t1", Some("kimi-code"), KIMI_IDLE, 1)])
                .is_empty());
        }
        let evts = w.poll(&[obs_gen("t1", Some("kimi-code"), KIMI_IDLE, 1)]);
        assert!(
            matches!(&evts[..], [InteractionEvent::Idle { .. }]),
            "Resolved 后 idle 检测照常: {evts:?}"
        );
    }

    #[test]
    fn non_whitelist_foreground_never_waits() {
        let mut w = watcher();
        // 前台不是白名单 agent(None):即使画面里有审批字样也不报
        // (白名单识别在上游,这里只信 agent_id)
        let evts = w.poll(&[obs("t1", None, KIMI_APPROVAL)]);
        assert!(evts.is_empty());
    }

    #[test]
    fn any_pattern_matches_covers_waiting_and_idle() {
        // glue 层失配诊断的命中信号(2026-08-28):waiting 与 idle 模式
        // 都算命中;不匹配的画面 / 空画面 / 未知 agent 都不算。
        let w = watcher();
        assert!(w.any_pattern_matches("kimi-code", &framed(KIMI_APPROVAL)));
        assert!(w.any_pattern_matches("kimi-code", &framed(KIMI_IDLE)));
        assert!(!w.any_pattern_matches("kimi-code", &framed(STATIC_NO_PROMPT)));
        assert!(!w.any_pattern_matches("kimi-code", &framed("")));
        assert!(!w.any_pattern_matches("no-such-agent", &framed(KIMI_APPROVAL)));
    }

    #[test]
    fn tab_gone_emits_resolved() {
        let mut w = watcher();
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_APPROVAL)]);
        // tab 从观察列表消失(close_shell_session 已清 history entry)
        let evts = w.poll(&[]);
        assert!(matches!(&evts[..], [InteractionEvent::Resolved { tab_id }] if tab_id == "t1"));
        // 再 poll 不重复 resolved
        assert!(w.poll(&[]).is_empty());
    }

    #[test]
    fn cli_patterns_do_not_cross_fire() {
        let mut w = watcher();
        // per-agent 隔离(2026-08-21 起补实测模式,2026-09-08 codex 加入后
        // 五个 builtin agent 均已配实测模式):
        // kimi 审批帧不命中 opencode 的实测模式(△ Permission required /
        // Allow once …),反之亦然,互不误报。
        assert!(w
            .poll(&[obs("t1", Some("opencode"), KIMI_APPROVAL)])
            .is_empty());
        assert!(w
            .poll(&[obs("t2", Some("kimi-code"), OPENCODE_APPROVAL_REAL)])
            .is_empty());
    }

    // coding 模式(2026-08-17):busy→idle 检测。kimi 忙碌时 spinner 帧使
    // 画面每次轮询都变;空闲时画面静止且尾部是输入框(│ > …│)。
    // 双重条件缺一不可:只静止会误报(用户盯着画面不动),只匹配会在
    // 长时间停在输入框的旧画面上反复报。
    const KIMI_BUSY_A: &str = "…\n  ⠋ deepseek-v4-flash thinking\n";
    const KIMI_BUSY_B: &str = "…\n  ⠙ deepseek-v4-flash thinking\n";
    const STATIC_NO_PROMPT: &str = "…\n  some static output line\n";

    #[test]
    fn busy_to_idle_emits_idle_once() {
        let mut w = watcher();
        // 忙碌:hash 每次变 → 永不 idle
        for i in 0..6 {
            let tail = if i % 2 == 0 { KIMI_BUSY_A } else { KIMI_BUSY_B };
            assert!(w.poll(&[obs("t1", Some("kimi-code"), tail)]).is_empty());
        }
        // 转空闲:第 1 次是新 hash(记 unchanged=0;状态行解析带一条
        // StatusUpdate,滤掉),再连续 3 次相同不发,
        // 第 4 次相同(unchanged=4)发一次 Idle
        assert!(drop_status(w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE)])).is_empty());
        for _ in 0..3 {
            assert!(w
                .poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE)])
                .is_empty());
        }
        let evts = w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE)]);
        assert_eq!(evts.len(), 1, "unchanged 达阈值应发一次 Idle");
        match &evts[0] {
            InteractionEvent::Idle {
                tab_id,
                agent_id,
                excerpt,
            } => {
                assert_eq!(tab_id, "t1");
                assert_eq!(agent_id, "kimi-code");
                assert!(!excerpt.is_empty());
            }
            other => panic!("expected Idle, got {other:?}"),
        }
        // 继续空闲:不重复发
        assert!(w
            .poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE)])
            .is_empty());
    }

    #[test]
    fn stable_tail_without_idle_pattern_never_idles() {
        let mut w = watcher();
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)]);
        for _ in 0..8 {
            assert!(w
                .poll(&[obs("t1", Some("kimi-code"), STATIC_NO_PROMPT)])
                .is_empty());
        }
    }

    // 真实捕获的 kimi-code v0.36.1 空闲帧形态(2026-08-17 实测 PTY
    // 流):输入框行尾带右框线 │,框下跟模型状态行与 context 行。
    // idle_patterns 的 `│\s*>\s*│` 必须命中这种形态。
    const KIMI_IDLE_REAL: &str = "╭──────────────────────────────────────────╮\n│ >                                                                        │\n╰──────────────────────────────────────────╯\nK3 thinking: high  …/proj  v1.3.1 [+6]\ncontext: 0% (0/1M)";

    #[test]
    fn busy_to_idle_matches_real_kimi_frame() {
        let mut w = watcher();
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)]);
        // 转空闲:第 1 次新 hash(状态行首解析带一条 StatusUpdate,
        // 滤掉),再连续 3 次相同不发,第 4 次发 Idle
        assert!(drop_status(w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE_REAL)])).is_empty());
        for _ in 0..3 {
            assert!(w
                .poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE_REAL)])
                .is_empty());
        }
        let evts = w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE_REAL)]);
        assert!(
            matches!(&evts[..], [InteractionEvent::Idle { .. }]),
            "真实空闲帧形态必须触发 Idle: {evts:?}"
        );
    }

    // 2026-09-01 实测误报回归:kimi-code 后台任务运行中,状态栏静态显示
    // `[N tasks running]`,输入框常驻屏上使 idle_patterns 恒命中,画面
    // 静止 ~10s 即误报「任务完成」(飞书推送的 excerpt 里就带着
    // `[2 tasks running]`)。busy_patterns 命中 = 否决 idle;任务跑完、
    // 状态行消失后才允许报。
    const KIMI_IDLE_TASKS_RUNNING: &str = "╭──────────────────────────────────────────╮\n│ >                                                                        │\n╰──────────────────────────────────────────╯\nauto K3 thinking: high  [2 tasks running]  …/proj\ncontext: 13% (132k/1M)";

    #[test]
    fn busy_indicator_suppresses_idle_until_tasks_finish() {
        let mut w = watcher();
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)]);
        // 后台任务运行中:静止 8 轮也不报 Idle(首轮状态行解析带一条
        // StatusUpdate,滤掉)
        assert!(
            drop_status(w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE_TASKS_RUNNING)]))
                .is_empty()
        );
        for _ in 0..7 {
            assert!(w
                .poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE_TASKS_RUNNING)])
                .is_empty());
        }
        // 任务跑完、状态行消失(画面变化 re-arm):静止达阈值后正常报 Idle
        // (状态行从 auto/13% 变 default/0%,首轮同样带 StatusUpdate)
        assert!(drop_status(w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE_REAL)])).is_empty());
        for _ in 0..3 {
            assert!(w
                .poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE_REAL)])
                .is_empty());
        }
        let evts = w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE_REAL)]);
        assert!(matches!(&evts[..], [InteractionEvent::Idle { .. }]));
    }

    // 2026-09-23(真实会话 f5006511 重放的 60s 假 idle 节拍器):goal 活跃
    // 期间 footer 计时器每分钟翻一次(hash 变 → Busy),随后 8s 静止 +
    // 空输入框常驻 → 误报 Idle,每个窗口烧一个 host 回合。goal 槽否决项
    // 必须压住这类静止帧;目标完成、footer 回到普通形态后恢复报 Idle。
    #[test]
    fn kimi_goal_active_static_frame_never_idles() {
        let mut w = watcher();
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)]);
        // goal 活跃:静止 11 轮也不报 Idle(首轮带 StatusUpdate,滤掉)
        assert!(
            drop_status(w.poll(&[obs("t1", Some("kimi-code"), KIMI2_WORKING_GOAL)])).is_empty()
        );
        for _ in 0..10 {
            assert!(w
                .poll(&[obs("t1", Some("kimi-code"), KIMI2_WORKING_GOAL)])
                .is_empty());
        }
        // 目标完成(goal 槽消失,画面变化 re-arm):静止达阈值后正常报
        // Idle —— 否决不永久压住
        assert!(drop_status(w.poll(&[obs("t1", Some("kimi-code"), KIMI2_IDLE_AUTO)])).is_empty());
        for _ in 0..3 {
            assert!(w
                .poll(&[obs("t1", Some("kimi-code"), KIMI2_IDLE_AUTO)])
                .is_empty());
        }
        let evts = w.poll(&[obs("t1", Some("kimi-code"), KIMI2_IDLE_AUTO)]);
        assert!(
            matches!(&evts[..], [InteractionEvent::Idle { .. }]),
            "goal 完成后必须恢复报 Idle: {evts:?}"
        );
    }

    #[test]
    fn busy_pattern_variants_zero_count_and_cross_agent() {
        // review 收紧(2026-09-01)的钉死:单数/大小写变体同样否决;
        // `[0 tasks running]`(任务全跑完的过渡帧)不否决 —— 否则若
        // kimi 在该态仍渲染指示,idle 将被永久压住(且 busy 期
        // idle_patterns 仍命中,聚合零命中闸抓不到这种静默失效)。
        let w = watcher();
        let singular = "│ > │\n[1 task running]";
        assert!(w.busy_matches("kimi-code", &framed(singular)));
        assert!(w.busy_matches("kimi-code", &framed("│ > │\n[3 Tasks Running]")));
        assert!(!w.busy_matches("kimi-code", &framed("│ > │\n[0 tasks running]")));
        // 跨 agent 隔离:kimi 的 busy 模式不误伤其它 agent 的判定;
        // 无 busy_patterns 的 agent 恒不否决。
        assert!(!w.busy_matches("claude-code", &framed(singular)));
        assert!(!w.busy_matches("opencode", &framed(singular)));
    }

    // 2026-09-23(f5006511 重放):goal-active 与前台 spinner 两个否决项。
    // goal 槽收窄到 `● active`(实测唯一活跃状态;kimi 图标惯例 ✓/●/○,
    // 完成态即便保留槽位也不会是 `● … active`)—— 防完成态永久压住
    // idle;spinner 以月相锚定,transcript 里的普通行文不误触发。
    #[test]
    fn kimi_goal_and_working_busy_patterns() {
        let w = watcher();
        let dialog_only =
            "Run this command?\n  $ echo [goal ● active 12s]\n1. Approve once\n2. Reject";
        let dialog_only = crate::pty::screen_frame::ScreenFrame::for_test(dialog_only, 0);
        assert!(!w.has_busy_indicator("kimi-code", &dialog_only));
        assert!(w.busy_region_unknown("kimi-code", &dialog_only));
        // 裸未归属 busy 指示帧(无输入锚点):由 has_busy_indicator 直接拒绝。
        let bare_busy = crate::pty::screen_frame::ScreenFrame::for_test("[1 task running]", 0);
        assert!(w.has_busy_indicator("kimi-code", &bare_busy));
        assert!(!w.is_idle("kimi-code", &bare_busy));
        // goal 槽:窄终端截断帧(单 badge)与 swarm 双 badge 帧都否决
        assert!(w.busy_matches("kimi-code", &framed(KIMI2_WORKING_GOAL)));
        assert!(w.busy_matches("kimi-code", &framed(KIMI2_WORKING_SWARM)));
        // 完成态(假设形态;图标惯例 ✓ = 完成)不否决 —— 防永久压 idle
        assert!(!w.busy_matches(
            "kimi-code",
            &framed("│ > │\n Never Ask  [goal ✓ done · 8m · 1 turn]  K3 thinking: high")
        ));
        // 普通空闲 footer 不否决
        assert!(!w.busy_matches("kimi-code", &framed(KIMI2_IDLE_AUTO)));
        // 前台 spinner(月相锚定)否决;无月相的行文不误触发
        assert!(w.busy_matches("kimi-code", &framed("│ > │\n  🌗 Working…  ━━━━━━")));
        assert!(!w.busy_matches(
            "kimi-code",
            &framed("│ > │\nThe agent is Working… on the fix")
        ));
        // 两种动词都否决(f5006511 实测:Working… 21398 次 / Orchestrating… 733 次,
        // 均带月相前缀)
        assert!(w.busy_matches("kimi-code", &framed("│ > │\n  🌑 Orchestrating…  ━━━")));
        // 大小写变体不静默失活(`(?i)` 同块约定)
        assert!(w.busy_matches("kimi-code", &framed("│ > │\n  🌗 WORKING…  ━━━")));
        assert!(w.busy_matches(
            "kimi-code",
            &framed("│ > │\n Never Ask  [goal ● ACTIVE · 3m · 1 turn]  K3 thinking: high")
        ));
        // 跨 agent 隔离
        assert!(!w.busy_matches("claude-code", &framed(KIMI2_WORKING_GOAL)));
    }

    // === 状态栏字段解析(2026-09-20,status_patterns → StatusUpdate)===

    /// 2026-10-30(最终评审 IMPORTANT 7 真机验收,Kimi Code 2.4.0 抓帧):
    /// kaya 托管的模型行显示名是「Provider (model)」—— **带空格的括号**。
    /// 旧正则的模型 token 只认「单词 / 单词」两段,遇到 `DeepSeek-offical
    /// (deepseek-flash)` 就**整行失配** → 模型 / 思考 / 权限三段全丢。
    #[test]
    fn parse_ui_status_kimi_provider_model_display_shape() {
        let w = watcher();
        // 真机帧(Kimi Code 2.4.0,切到 Never Ask 之后的状态行)。
        const REAL: &str = " Never Ask  DeepSeek-offical (deepseek-flash) thinking: high  \u{2026}/proj   /model: switch model";
        let st = w
            .parse_ui_status("kimi-code", &framed(REAL))
            .unwrap_or_else(|| panic!("未解析出状态段:{REAL}"));
        assert_eq!(st.permission.as_deref(), Some("never ask"), "{st:?}");
        assert_eq!(st.thinking.as_deref(), Some("high"), "{st:?}");
        // 无徽标的那一形态:模型行同样带括号。
        const REAL2: &str = " Kimi-code-3523 (k3.1-pro) thinking: high  \u{2026}/proj";
        let st = w
            .parse_ui_status("kimi-code", &framed(REAL2))
            .unwrap_or_else(|| panic!("未解析出状态段:{REAL2}"));
        assert_eq!(st.thinking.as_deref(), Some("high"), "{st:?}");
        assert_eq!(
            st.model.as_deref(),
            Some("Kimi-code-3523 (k3.1-pro)"),
            "{st:?}"
        );
        // 无徽标 → 权限走「缺省补 manual」。
        assert_eq!(st.permission.as_deref(), Some("manual"), "{st:?}");
    }

    /// 2026-10-30(最终评审 IMPORTANT 7 真机验收,Claude Code v2.1.312
    /// 抓帧):权限行的**字形与文案随模式变化** ——
    /// `⏵⏵ auto mode on` / `⏸ manual mode on` /
    /// `⏵⏵ accept edits on`(**没有 " mode"**)/ `⏸ plan mode on`。
    /// 旧正则只认 `⏵⏵ … mode` → 切到 manual / plan / accept edits 后
    /// 状态栏解析不到 → 运行时配置判「未生效」。
    #[test]
    fn parse_ui_status_claude_permission_glyphs() {
        let w = watcher();
        for (frame, expected) in [
            ("⏵⏵ auto mode on (shift+tab to cycle)", "auto"),
            ("⏸ manual mode on", "manual"),
            ("⏵⏵ accept edits on (shift+tab to cycle)", "accept edits"),
            ("⏸ plan mode on (shift+tab to cycle)", "plan"),
        ] {
            let st = w
                .parse_ui_status("claude-code", &framed(frame))
                .unwrap_or_else(|| panic!("未解析出权限段:{frame}"));
            assert_eq!(st.permission.as_deref(), Some(expected), "帧:{frame}");
        }
    }

    #[test]
    fn parse_ui_status_kimi_full_frame() {
        let w = watcher();
        // 无前缀帧:permission 缺省补 "manual"(thinking 命中 = 状态行
        // 确在屏上,只是 kimi 2.x 的 manual 模式不渲染模式 badge)
        let st = w
            .parse_ui_status("kimi-code", &framed(KIMI_IDLE_REAL))
            .unwrap();
        assert_eq!(st.model.as_deref(), Some("K3"));
        assert_eq!(st.thinking.as_deref(), Some("high"));
        assert_eq!(st.permission.as_deref(), Some("manual"));
        assert_eq!(st.context_pct, Some(0));
        assert_eq!(st.context_detail.as_deref(), Some("0/1M"));
        // minimal 档(2026-10-24 review 真机复验):Kimi Code 2.3.0 接受该档,
        // kaya 会把它写进 `default_effort`,footer 因而可能渲染
        // `thinking: minimal` —— 正则必须认得,否则状态栏丢档、第二维语义
        // 后验永远判不确认。
        const KIMI_MINIMAL: &str = "╭──────────────────────────────────────────╮\n│ >                                                                        │\n╰──────────────────────────────────────────╯\nK3 thinking: minimal  …/proj\ncontext: 0% (0/1M)";
        let st = w
            .parse_ui_status("kimi-code", &framed(KIMI_MINIMAL))
            .unwrap();
        assert_eq!(st.thinking.as_deref(), Some("minimal"));
        assert_eq!(st.model.as_deref(), Some("K3"));
        // auto 前缀帧:permission = "auto";含 [N tasks running] 槽位不干扰
        let st = w
            .parse_ui_status("kimi-code", &framed(KIMI_IDLE_TASKS_RUNNING))
            .unwrap();
        assert_eq!(st.model.as_deref(), Some("K3"));
        assert_eq!(st.permission.as_deref(), Some("auto"));
        assert_eq!(st.context_pct, Some(13));
        assert_eq!(st.context_detail.as_deref(), Some("132k/1M"));
        // busy spinner 行(`thinking` 无冒号)不解析出任何段
        assert!(w
            .parse_ui_status("kimi-code", &framed(KIMI_BUSY_A))
            .is_none());
        // 跨 agent 隔离 / 无 status_patterns 的 agent / 空尾部 → None
        // (2026-09-23:opencode 已有 status_patterns,此处仅跨 agent 冒烟
        // —— kimi 帧无 `╹▀` 底边,opencode 结构锚必然不命中;不存在
        // agent 走无匹配表分支)
        assert!(w
            .parse_ui_status("opencode", &framed(KIMI_IDLE_REAL))
            .is_none());
        assert!(w
            .parse_ui_status("no-such-agent", &framed(KIMI_IDLE_REAL))
            .is_none());
        assert!(w.parse_ui_status("kimi-code", &framed("")).is_none());
    }

    // kimi-code 2.0.2 实测帧(2026-09-20 本机 capture-pty + dump-screen 还原,
    // /tmp 工作目录,100×30;四种权限模式各一份)。2.x footer 与 0.39 时代
    // 三处不同:行首带一个前导空格(旧 `^` 锚全被挡);模式 badge 是显示名
    // `Never Ask` / `Ask When Needed` / `plan`(manual 无 badge),不是
    // `auto|yolo|plan`;context 行右对齐(行首一串空格,旧 `^context:` 不
    // 命中)。证据另见 SEA bundle 的 buildSlots / PERMISSION_MODE_DISPLAY_NAMES。
    const KIMI2_IDLE_MANUAL: &str = "╭──────────────────────────────────────────╮\n│ >                                                                        │\n╰──────────────────────────────────────────╯\n K3 thinking: high  /private/tmp/kaya-kimi-cap  ask Kimi to schedule tasks, e.g. \"remind me at 5pm\"\n                                                                                 context: 0% (0/1M)";
    const KIMI2_IDLE_AUTO: &str = "╭──────────────────────────────────────────╮\n│ >                                                                        │\n╰──────────────────────────────────────────╯\n Never Ask  K3 thinking: high  /private/tmp/kaya-kimi-cap                 /init: generate AGENTS.md\n                                                                                 context: 0% (0/1M)";
    const KIMI2_IDLE_YOLO: &str = "╭──────────────────────────────────────────╮\n│ >                                                                        │\n╰──────────────────────────────────────────╯\n Ask When Needed  K3 thinking: high  /private/tmp/kaya-kimi-cap\n                                                                                 context: 0% (0/1M)";
    const KIMI2_IDLE_PLAN: &str = "╭──────────────────────────────────────────╮\n│ >                                                                        │\n╰──────────────────────────────────────────╯\n plan  K3 thinking: high  /private/tmp/kaya-kimi-cap    @: mention files | ! to run a shell command\n                                                                                 context: 0% (0/1M)";

    // 2026-09-23(2.0.2 真实会话 f5006511 屏幕重放实测,50 列):swarm / goal
    // 运行态的假 idle 触发帧 —— 空输入框常驻(idle_patterns 命中),goal 槽
    // 静态停在 footer(窗口内唯一周期变化是 goal 计时器),修复前无任何
    // 否决项,8s 静止即被误判「已完成」,~60s 一次假 idle 风暴。
    // 内容为真实 15 行 tail 的底部 13 行(上方两行为会话撞 5 小时配额
    // 的报错尾部,与本态无关,略);goal 槽后模型段被窄终端截断为 `K3 thi…`。
    const KIMI2_WORKING_GOAL: &str = " ─────────────────────────────────────────────────\n   Todo\n   ✓ 第2轮复审+修复（98fe116）\n   ● 第3轮终审：修 Critical-1（商户单号混入 pay...\n   ○ 汇总验证 + 提交推送 PR #25\n   ○ CI 绿 → 合并 PR #25\n   ○ 末轮确认无问题 → 收尾\n   … +1 more (1 done) · ctrl+t to expand\n ╭───────────────────────────────────────────────╮\n │ >                                             │\n ╰───────────────────────────────────────────────╯\n Never Ask  [goal ● active · 7m · 1 turn]  K3 thi…\n                            context: 20% (201k/1M)";

    // 同批重放的 swarm 双 badge 形态(原始字节流提取:`Never Ask` + `swarm`
    // 两个 badge,goal 槽后模型段完全放不下,只剩 `…`)。修复前 permission /
    // model / thinking 全不命中;修复后 permission = "never ask"。
    // 注:所取帧的 footer 即屏尾(该 moment context 行不在屏上),故帧内
    // 不附 context 行;单行 fixture 的 context None 断言仅为此帧形态,
    // 不代表 swarm 帧恒无 context 行(多数帧 footer 下方仍有 context)。
    const KIMI2_WORKING_SWARM: &str = " Never Ask swarm  [goal ● active · 24m · 1 turn] …";

    // 2026-10-01(2.1.1 真实帧,tab 671caa28 终端日志原始字节流提取):
    // 2.1.1 footer 模型名带空格(`K2.8 Preview`,2.0.2 时代是 `K3` 单词),
    // 且 cwd 槽后新增分支槽 `feat/paddle-channel [+186]`。2.0.2 正则的
    // 模型 token 不允许空格,model / thinking / permission 三段同时失配
    // (侧栏只剩 context 行 —— 它独立锚定不受影响)。
    const KIMI21_IDLE_AUTO: &str = "╭──────────────────────────────────────────╮\n│ >                                                                        │\n╰──────────────────────────────────────────╯\n Never Ask  K2.8 Preview thinking: high  …/Downloads/github/example-service  feat/paddle-channel [+186]\n                                                                                 context: 7% (68.3k/1M)";

    #[test]
    fn parse_ui_status_kimi21_spaced_model_name() {
        let w = watcher();
        let st = w
            .parse_ui_status("kimi-code", &framed(KIMI21_IDLE_AUTO))
            .unwrap();
        assert_eq!(st.permission.as_deref(), Some("never ask"));
        assert_eq!(st.model.as_deref(), Some("K2.8 Preview"));
        assert_eq!(st.thinking.as_deref(), Some("high"));
        assert_eq!(st.context_pct, Some(7));
        assert_eq!(st.context_detail.as_deref(), Some("68.3k/1M"));
        // manual 形态(无 badge)同款模型名
        let st = w
            .parse_ui_status(
                "kimi-code",
                &framed(" K2.8 Preview thinking: high  /p\n context: 7%"),
            )
            .unwrap();
        assert_eq!(st.model.as_deref(), Some("K2.8 Preview"));
        assert_eq!(st.permission.as_deref(), Some("manual"));
        // 防回归:带空格模型词的 prose 行不误抓(`thinking` 后无档位/槽位
        // 收尾仍不命中;`K2.8 Preview thinking about it` 不得出模型)
        let prose = " K2.8 Preview thinking about it\n K3 thinking: high  /p\n context: 3%";
        let st = w.parse_ui_status("kimi-code", &framed(prose)).unwrap();
        assert_eq!(st.model.as_deref(), Some("K3"));
    }

    #[test]
    fn parse_ui_status_kimi2_real_frames() {
        let w = watcher();
        // manual:无 badge → permission 兜底 "manual";前导空格 / 右对齐
        // context 都必须命中
        let st = w
            .parse_ui_status("kimi-code", &framed(KIMI2_IDLE_MANUAL))
            .unwrap();
        assert_eq!(st.model.as_deref(), Some("K3"));
        assert_eq!(st.thinking.as_deref(), Some("high"));
        assert_eq!(st.permission.as_deref(), Some("manual"));
        assert_eq!(st.context_pct, Some(0));
        assert_eq!(st.context_detail.as_deref(), Some("0/1M"));
        // auto / yolo / plan:badge 显示名解析 + model 不被 badge 干扰
        let st = w
            .parse_ui_status("kimi-code", &framed(KIMI2_IDLE_AUTO))
            .unwrap();
        assert_eq!(st.permission.as_deref(), Some("never ask"));
        assert_eq!(st.model.as_deref(), Some("K3"));
        let st = w
            .parse_ui_status("kimi-code", &framed(KIMI2_IDLE_YOLO))
            .unwrap();
        assert_eq!(st.permission.as_deref(), Some("ask when needed"));
        assert_eq!(st.model.as_deref(), Some("K3"));
        let st = w
            .parse_ui_status("kimi-code", &framed(KIMI2_IDLE_PLAN))
            .unwrap();
        assert_eq!(st.permission.as_deref(), Some("plan"));
        assert_eq!(st.model.as_deref(), Some("K3"));
        // goal 槽插在 mode 与 model 之间时模型仍能解析
        let goal = " Never Ask [goal ● active 4m 7 turns]  K3 thinking: high  /p\n context: 1%";
        let st = w.parse_ui_status("kimi-code", &framed(goal)).unwrap();
        assert_eq!(st.model.as_deref(), Some("K3"));
        assert_eq!(st.permission.as_deref(), Some("never ask"));
        // effort=on 无档位(裸 ` thinking` 后缀)+ context 明细缺失的降级形态
        let st = w
            .parse_ui_status("kimi-code", &framed(" K3 thinking  /p\n context: 3%"))
            .unwrap();
        assert_eq!(st.model.as_deref(), Some("K3"));
        assert!(st.thinking.is_none());
        // v2.3.5 review NIT-3:裸 ` thinking` 形态 thinking 不命中,但 model
        // 命中 = footer 确在屏 + 无 badge → permission 同样兜底 "manual"
        assert_eq!(st.permission.as_deref(), Some("manual"));
        assert_eq!(st.context_pct, Some(3));
        assert!(st.context_detail.is_none());
        // tip 文案含 "thinking" 字样不误抓模型(行首锚定的意义:tip 永远
        // 在右槽,不是行首)
        let tip = " K3 thinking: high  /p  while thinking about it\n context: 3%";
        assert_eq!(
            w.parse_ui_status("kimi-code", &framed(tip))
                .unwrap()
                .model
                .as_deref(),
            Some("K3")
        );
        // 行首自然语言行(流式输出在 footer 上方,leftmost-first 会先命中)
        // 不误抓:`When thinking about…` 不是槽位收尾,不遮蔽真 footer 模型
        let prose =
            "When thinking about the rollout, we should…\n K3 thinking: high  /p\n context: 3%";
        let st = w.parse_ui_status("kimi-code", &framed(prose)).unwrap();
        assert_eq!(st.model.as_deref(), Some("K3"));
        // 行首 `Plan …` / `Never ask …` 自然语言不误翻权限段(同行无
        // `thinking` 链 → 不命中 badge,fallback 仍是 manual)
        let prose = "Plan the migration steps carefully\n K3 thinking: high  /p\n context: 3%";
        let st = w.parse_ui_status("kimi-code", &framed(prose)).unwrap();
        assert_eq!(st.permission.as_deref(), Some("manual"));
        let prose = "Never ask again, just do it\n K3 thinking: high  /p\n context: 3%";
        let st = w.parse_ui_status("kimi-code", &framed(prose)).unwrap();
        assert_eq!(st.permission.as_deref(), Some("manual"));
    }

    // Kimi Code 2.5.0 实测帧(2026-11-06,隔离环境内真实会话抓取):
    // 2.5.0 的 footer **不再渲染 `thinking:` 档位段**,形态变成
    // `[ <mode badge>  ]<model>  <cwd>  <tip>` —— cwd 槽在窄终端下以
    // `…/` 开头(路径被截断)。
    //
    // 旧正则要求 model 后面必须跟 `thinking: 档位` / `thinking` + 槽 /
    // 截断梯,因此这些 2.5.0 帧**整行失配** → 模型 / 权限两段全丢
    // (状态栏看着有内容,解析却是空)。修法:给 model / permission 增加
    // 「cwd 槽」这条收尾(模型名 + 两个以上空白 + 绝对/截断路径)。
    const KIMI25_IDLE_MANUAL: &str = " live-a  …/kaya-t3-a5u5i82o/run/work                          /auto when you want Kimi to handle approvals and keep going; only plans in Plan mode wait for you\n                                                                                                                                            context: 0% (0/32k)";
    const KIMI25_IDLE_AUTO: &str = " Never Ask  live-a  …/kaya-t3-7hl4vmvh/run/work                                                                                       /init: generate AGENTS.md\n                                                                                                                                            context: 0% (0/32k)";
    const KIMI25_IDLE_YOLO: &str = " Ask When Needed  live-a  …/kaya-t3-xjutf19j/run/work                       /yolo to skip most approvals for trusted batch work, only use it in repos you trust\n                                                                                                                                            context: 0% (0/32k)";
    const KIMI25_IDLE_PLAN: &str = " plan  live-a  …/kaya-t3-5y7ymq4k/run/work                                                                   /goal for multi-step work with a clear finish line\n                                                                                                                                            context: 0% (0/32k)";

    #[test]
    fn parse_ui_status_kimi25_real_frames() {
        let w = watcher();
        // Always Ask(manual):**没有 badge**(2.5.0 仍如此)→ 兜底 "manual"。
        let st = w
            .parse_ui_status("kimi-code", &framed(KIMI25_IDLE_MANUAL))
            .unwrap();
        assert_eq!(st.model.as_deref(), Some("live-a"), "{st:?}");
        assert_eq!(st.permission.as_deref(), Some("manual"), "{st:?}");
        assert_eq!(st.context_pct, Some(0));
        assert_eq!(st.context_detail.as_deref(), Some("0/32k"));
        // Ask When Needed / Never Ask:badge 显示名 → 规范化值。
        let st = w
            .parse_ui_status("kimi-code", &framed(KIMI25_IDLE_YOLO))
            .unwrap();
        assert_eq!(st.permission.as_deref(), Some("ask when needed"), "{st:?}");
        assert_eq!(st.model.as_deref(), Some("live-a"), "{st:?}");
        let st = w
            .parse_ui_status("kimi-code", &framed(KIMI25_IDLE_AUTO))
            .unwrap();
        assert_eq!(st.permission.as_deref(), Some("never ask"), "{st:?}");
        assert_eq!(st.model.as_deref(), Some("live-a"), "{st:?}");
        // Plan:badge 是 `plan`(小写)→ 运行时配置适配器据此**零按键**拒绝。
        let st = w
            .parse_ui_status("kimi-code", &framed(KIMI25_IDLE_PLAN))
            .unwrap();
        assert_eq!(st.permission.as_deref(), Some("plan"), "{st:?}");
        assert_eq!(st.model.as_deref(), Some("live-a"), "{st:?}");
        // 2.5.0 的 footer 没有档位段 → thinking 保持 None(不猜)。
        assert!(st.thinking.is_none(), "{st:?}");
    }

    /// Kimi Code 2.5.3 **窄终端(52 列)**实测帧(2026-11-11 桌面验收真实 run
    /// `8ce5410e3a4c`,同一 pane 的 PTY 原始字节流还原):
    ///
    /// ```text
    ///  Ask When Needed  isolated mock (live-a) thinking:…
    ///                                context: 0% (0/256k)
    /// ```
    ///
    /// badge 一出现,footer 行就被屏幕边缘截断:**档位槽被切在冒号后面**
    /// (`thinking:` + U+2026 省略号)。这一形态下:
    /// - 旧的收尾梯只认 `t…`/`th…`/…/`thinkin…`(**不含完整 `thinking` 词**,
    ///   以免 `Still thinking…` 这类行文误抓)→ `thinking:…` **整行失配**;
    /// - 于是 model / permission 两段全丢 → 运行时配置的 Permission 核验
    ///   永远拿不到生效证据(真机:`/permission` 已提交成功、状态栏也确实
    ///   显示 `Ask When Needed`,字段仍判 `agent_runtime_verify_failed`)。
    ///
    /// 修法:收尾增加「档位槽被截断」这一形态(`thinking:` + 省略号)。
    const KIMI253_NARROW_BADGE_FRAME: &str = " Ask When Needed  isolated mock (live-a) thinking:\u{2026}\n                               context: 0% (0/256k)";

    #[test]
    fn parse_ui_status_kimi253_narrow_badge_frame_keeps_model_and_permission() {
        let w = watcher();
        let st = w
            .parse_ui_status("kimi-code", &framed(KIMI253_NARROW_BADGE_FRAME))
            .unwrap();
        // badge 显示名 → 规范化值(与 2.5.0 宽终端帧同款口径)。
        assert_eq!(st.permission.as_deref(), Some("ask when needed"), "{st:?}");
        // 模型名(带空格的括号形态)仍要认得。
        assert_eq!(
            st.model.as_deref(),
            Some("isolated mock (live-a)"),
            "{st:?}"
        );
        // 档位本身**不在屏上**(被切在冒号后)→ thinking 保持 None(不猜)。
        assert!(st.thinking.is_none(), "{st:?}");
        assert_eq!(st.context_pct, Some(0));
        assert_eq!(st.context_detail.as_deref(), Some("0/256k"));
    }

    /// 回归(run ade22e6ef4bf,2026-11-16):Kimi Code **2.6.1** 52 列窄终端
    /// 选中 `Ask When Needed` 后 footer 截成 `thinking: …`(冒号 + 空格 +
    /// U+2026)。旧正则只认 `thinking:…`,model / permission 两段整行失配 →
    /// Permission 核验读到 `permission=None`(permission_verify_unreadable)。
    #[test]
    fn parse_ui_status_kimi261_narrow_badge_frame_keeps_model_and_permission() {
        let w = watcher();
        let frame = " Ask When Needed  isolated mock (live-a) thinking: …\n                               context: 0% (0/256k)";
        let st = w.parse_ui_status("kimi-code", &framed(frame)).unwrap();
        assert_eq!(st.permission.as_deref(), Some("ask when needed"), "{st:?}");
        assert_eq!(
            st.model.as_deref(),
            Some("isolated mock (live-a)"),
            "{st:?}"
        );
        // 档位被截掉 → thinking 保持 None(不猜)。
        assert!(st.thinking.is_none(), "{st:?}");
        assert_eq!(st.context_pct, Some(0));
        assert_eq!(st.context_detail.as_deref(), Some("0/256k"));
    }

    /// 护栏:上面的归一化只作用于**行首 badge** 的 footer 行;transcript
    /// prose(`Still thinking: …`)不得被归一化后误抓成状态证据。
    #[test]
    fn parse_ui_status_kimi_prose_with_truncated_thinking_is_not_evidence() {
        let w = watcher();
        let prose = "Still thinking: …\nKeep thinking: …\nWe suggest thinking: …";
        assert!(
            w.parse_ui_status("kimi-code", &framed(prose)).is_none(),
            "prose 不得被 footer 截断归一化波及"
        );
    }

    /// 负例(2026-11-17,review agent-6):badge 前缀不是 badge 词边界。
    /// `automatic` / `planning` / `towering` 不能被 `auto` / `plan` / `tower`
    /// 的前缀匹配当成权限行;带尾随正文的 `thinking: … because …` 也不是
    /// 右缘物理截断。
    #[test]
    fn parse_ui_status_kimi_badge_prefix_and_trailing_prose_are_not_evidence() {
        let w = watcher();
        for prose in [
            "automatic thinking: …",
            "planning thinking: …",
            "towering thinking: …",
            "auto thinking: … because the tool needs it",
            "Ask When Needed thinking: … because the report needs it",
        ] {
            assert!(
                w.parse_ui_status("kimi-code", &framed(prose)).is_none(),
                "badge 前缀 / 尾随正文不得成为状态证据: {prose}"
            );
        }
    }

    /// 回归:badge 的合法 `]` 形态(catalog 的 `\]?`)也必须按同一精确
    /// 分隔接受,不能被前缀边界误伤。
    #[test]
    fn parse_ui_status_kimi261_bracketed_badge_truncation_still_normalizes() {
        let w = watcher();
        for frame in [
            "[Ask When Needed] isolated mock (live-a) thinking: …",
            "Ask When Needed] isolated mock (live-a) thinking: …",
        ] {
            let st = w.parse_ui_status("kimi-code", &framed(frame)).unwrap();
            assert_eq!(
                st.permission.as_deref(),
                Some("ask when needed"),
                "{frame}: {st:?}"
            );
            assert_eq!(
                st.model.as_deref(),
                Some("isolated mock (live-a)"),
                "{frame}: {st:?}"
            );
            assert!(st.thinking.is_none(), "{frame}: {st:?}");
        }
    }

    /// 回归:模型括号里含 `thinking:` 时,归一化必须定位**真正的**
    /// `thinking: …` 槽(精确槽/最后槽),不能被括号里的同名字符串抢先。
    #[test]
    fn parse_ui_status_kimi261_model_with_thinking_colon_still_normalizes() {
        let w = watcher();
        let frame = " Ask When Needed  provider (thinking:mock) thinking: …\n                               context: 0% (0/256k)";
        let st = w.parse_ui_status("kimi-code", &framed(frame)).unwrap();
        assert_eq!(st.permission.as_deref(), Some("ask when needed"), "{st:?}");
        assert_eq!(
            st.model.as_deref(),
            Some("provider (thinking:mock)"),
            "{st:?}"
        );
        assert!(st.thinking.is_none(), "{st:?}");
    }

    /// 负例(2026-11-06):**纯 transcript prose 不得变成权限证据**。
    ///
    /// 「Never ask again, just do it」这行行首就是 badge 词,但后面跟的
    /// 不是 footer 槽位 → 不得解析成 `never ask`;整段 prose 里也没有模型
    /// 槽 → 整帧**不得产出任何权限结论**(None,而不是猜一个 manual)。
    #[test]
    fn parse_ui_status_kimi25_transcript_prose_is_not_evidence() {
        let w = watcher();
        let prose =
            "Never ask again, just do it\nAsk When Needed for the report\nalways ask me anything";
        assert!(
            w.parse_ui_status("kimi-code", &framed(prose)).is_none(),
            "prose 不得产出权限 / 模型证据"
        );
    }

    /// Task 4(2026-11-23 spec §8.1):assistant 正文里出现**能被 kimi 正则
    /// 真实命中**的状态形行(`K3 thinking: high…`,不是 `model=…` 这种
    /// 永远不命中的串)时,只要它不在屏底 footer 位置就不得参与字段
    /// 抽取 —— 正例取底部真实 footer(thinking 取 footer 的 low,而非
    /// 正文行的 high);footer 不在屏时整帧解析落空(None)。
    #[test]
    fn parse_ui_status_assistant_body_status_shaped_line_is_not_a_status_bar() {
        let w = watcher();
        // 正文行本身可被 kimi 模型 / thinking 正则命中,但位于输入框之上;
        // 真实 footer 在屏底(thinking 档位与正文行不同,可判别取了谁)。
        let body = "…\nK3 thinking: high from an earlier session\nmore transcript\n ╭──────────╮\n │ >        │\n ╰──────────╯\n  K3 thinking: low  …/proj\n  context: 3% (3k/1M)";
        let st = w
            .parse_ui_status("kimi-code", &framed(body))
            .expect("真实底部 footer 必须解析");
        assert_eq!(st.model.as_deref(), Some("K3"));
        assert_eq!(
            st.thinking.as_deref(),
            Some("low"),
            "thinking 必须取屏底 footer(low),不得取正文行(high): {st:?}"
        );
        assert_eq!(st.context_pct, Some(3));

        // footer 滚出屏幕(只剩正文 + 输入框):没有状态栏区域 → None,
        // 正文行不得凑出字段。
        let no_footer = "…\nK3 thinking: high from an earlier session\nmore transcript\n ╭──────────╮\n │ >        │\n ╰──────────╯";
        assert!(
            w.parse_ui_status("kimi-code", &framed(no_footer)).is_none(),
            "无 footer 帧不得从 assistant 正文凑状态证据"
        );
    }

    /// Task 4 review:底部 3 行结构锚回退窗口内的**状态形正文行** ——
    /// kimi / codex / claude 的状态模式都是单行锚,真实 footer 恒为屏底
    /// 连续行(逐行主扫描覆盖);给它们开底部窗口曾把窗口内的正文行
    /// 误读成状态栏(实测:`K3 thinking: high` 消息行 → model/thinking/
    /// manual;`gpt-5 · /proj` 消息行 → model)。约束:回退只对模式串
    /// 含 `\n` 跨行锚的 agent(opencode)启用,单行 agent 一律 None。
    /// 三个负例的正文行都**真实命中**各自的模式正则,且落在旧回退
    /// 会检查的底部窗口内 —— 本测试确实走到被约束的分支。
    #[test]
    fn parse_ui_status_bottom_window_body_lines_are_not_evidence_for_single_line_agents() {
        let w = watcher();
        // kimi:状态形消息行在底部 3 行窗口内,屏底是一行无关正文
        // (不与消息行连续)—— 正是旧回退会误吞的位置。
        let kimi_frame = "…\nK3 thinking: high\n(unrelated trailing output)";
        assert!(
            w.parse_ui_status("kimi-code", &framed(kimi_frame))
                .is_none(),
            "kimi 单行模式:窗口内状态形正文行不得成状态证据"
        );
        // codex:`<model> · <cwd>` 形消息行 + 屏底无关行。
        let codex_frame = "…\ngpt-5 · /proj\n trailing note";
        assert!(
            w.parse_ui_status("codex", &framed(codex_frame)).is_none(),
            "codex 单行模式:窗口内状态形正文行不得成状态证据"
        );
        // claude:权限行形消息行 + 屏底无关行。
        let claude_frame = "…\n⏵⏵ auto mode on (shift+tab to cycle)\ntrailing note";
        assert!(
            w.parse_ui_status("claude-code", &framed(claude_frame))
                .is_none(),
            "claude 单行模式:窗口内权限形正文行不得成状态证据"
        );
    }

    /// Task 4 review —— opencode **刻意残余**边界:输入框状态行与消息区
    /// 共享 `┃` 边框形状语言,模式串的跨行锚(`状态行 + 底边 ╹▀`)**无法
    /// 区分**「输入框最后一格的状态行」与「紧贴底边、含
    /// `build|plan · …` 的消息行」 —— 把真实夹具的状态行字节级替换成
    /// 消息形正文行,形状启发式照样解析出 model/permission(假证据)。
    /// 收窄需要样式帧证据或 TUI 结构知识(阶段 3 健康度语料方向),此处
    /// 如实锁定当前行为并记 `docs/minor-issues.md`;本用例是**边界登记**,
    /// 不是「已解决」证明。
    #[test]
    fn parse_ui_status_opencode_message_line_above_border_is_unknowable_shape_boundary() {
        let w = watcher();
        // 真实捕获帧(OPENCODE_STATUS_REAL,1.18.32 字节级)只把状态行换成
        // 消息形正文行:布局 / `┃` 前缀 / 底边 / 引号草稿全部不变。
        let false_body = OPENCODE_STATUS_REAL.replace(
            "Build · DeepSeek V4.1 Flash OpenCode Go · max",
            "plan · reviewed the diff",
        );
        let st = w
            .parse_ui_status("opencode", &framed(false_body))
            .expect("刻意残余:形状无法区分,当前会解析(见 docs/minor-issues.md)");
        assert_eq!(st.model.as_deref(), Some("reviewed the diff"));
        assert_eq!(st.permission.as_deref(), Some("plan"));
        // 真实状态行不受影响(既有真实夹具测试已锁,这里再锚定正例)。
        let real = w
            .parse_ui_status("opencode", &framed(OPENCODE_STATUS_REAL))
            .expect("真实状态行必须解析");
        assert_eq!(
            real.model.as_deref(),
            Some("DeepSeek V4.1 Flash OpenCode Go")
        );
    }

    /// 负例(台账 252,2026-11-21):**精确 badge + thinking 槽、但 badge 与
    /// 槽之间没有真实模型 token** 的行,不得参与 model / permission /
    /// thinking 匹配。归一化会把 `thinking: …` 收成 `thinking:…`,随后
    /// model 正则的 badge 可选组会把 badge 本身误读成模型
    /// (`auto thinking:…` → model="auto"),再触发「缺省补 manual」回落 —
    /// 整行唯一的真实 token 是权限 badge,模型槽根本不在屏上。
    #[test]
    fn parse_ui_status_kimi_badge_thinking_slot_without_model_is_not_evidence() {
        let w = watcher();
        for frame in [
            "auto thinking: …",
            "Auto thinking: …",
            "AUTO thinking: …",
            "[auto] thinking: …",
            "auto] thinking: …",
            "plan thinking: …",
            "yolo thinking:…",
            "swarm thinking:…",
            "ask when needed thinking:…",
            // 字母级联截断(compact 形态同样不得误读):
            "tower t…",
            "auto thi…",
            "plan thinkin…",
        ] {
            assert!(
                w.parse_ui_status("kimi-code", &framed(frame)).is_none(),
                "badge + thinking 槽、无模型 token 的行不得成为状态证据: {frame}"
            );
        }
    }

    /// 配套正例:含假 badge 行的帧里,**其它行( Context)照常解析**;
    /// 真实「badge + 模型 + 截断槽」的窄终端帧不受守卫影响(见
    /// `parse_ui_status_kimi261_narrow_badge_frame_keeps_model_and_permission`)。
    #[test]
    fn parse_ui_status_kimi_badge_slot_without_model_keeps_other_lines() {
        let w = watcher();
        let frame = "auto thinking: …\n                               context: 0% (0/256k)";
        let st = w.parse_ui_status("kimi-code", &framed(frame)).unwrap();
        assert!(
            st.model.is_none() && st.permission.is_none() && st.thinking.is_none(),
            "假 badge 行不得产出 model/permission/thinking:{st:?}"
        );
        assert_eq!(st.context_pct, Some(0), "Context 行照常解析:{st:?}");
        assert_eq!(st.context_detail.as_deref(), Some("0/256k"));
        // 真实帧(带模型 token)仍走归一化命中:
        let real =
            " Ask When Needed  isolated mock (live-a) thinking: …\n                               context: 0% (0/256k)";
        let st = w.parse_ui_status("kimi-code", &framed(real)).unwrap();
        assert_eq!(st.permission.as_deref(), Some("ask when needed"), "{st:?}");
        assert_eq!(
            st.model.as_deref(),
            Some("isolated mock (live-a)"),
            "{st:?}"
        );
    }

    /// 同步回归(台账 253):`KIMI_PERMISSION_BADGES` 必须与内嵌 catalog
    /// `kimi-code` permission 正则的**首 capture 组**逐字同集 —— 从 catalog
    /// 正则本身提取分支集合(不是另一份手抄清单),增删 badge 时这里立刻红。
    #[test]
    fn kimi_permission_badges_match_catalog_capture() {
        let catalog = load_catalog_from(None);
        let kimi = catalog
            .agents
            .iter()
            .find(|agent| agent.id == "kimi-code")
            .expect("kimi-code 必须在内嵌 catalog 里");
        let pattern = kimi
            .status_patterns
            .as_ref()
            .and_then(|sp| sp.permission.as_ref())
            .expect("kimi-code 必须有 permission status_pattern");
        // 手取首 capture 组:跳过 `(?i...)` 这类 flag 组,第一对圆括号即到
        // 匹配 close;组内按顶层 `|` 分支(不做 regex 语义解析,只数括号深度)。
        let start = pattern
            .char_indices()
            .find(|(index, ch)| *ch == '(' && pattern.as_bytes().get(index + 1) != Some(&b'?'))
            .map(|(index, _)| index)
            .expect("permission 正则必须有 capture 组");
        let mut depth = 0usize;
        let mut end = None;
        for (index, ch) in pattern.char_indices().skip(start) {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(index);
                        break;
                    }
                }
                _ => {}
            }
        }
        let end = end.expect("capture 组必须闭合");
        let mut from_catalog: Vec<String> = pattern[start + 1..end]
            .split('|')
            .map(|branch| branch.trim().to_string())
            .collect();
        from_catalog.sort();
        let mut from_constant: Vec<String> = KIMI_PERMISSION_BADGES
            .iter()
            .map(|badge| badge.to_string())
            .collect();
        from_constant.sort();
        assert_eq!(
            from_catalog, from_constant,
            "KIMI_PERMISSION_BADGES 与 catalog permission 首 capture 必须逐字同集 \
             (改 badge 时两侧同步,不允许静默漂移)"
        );
    }

    // 2026-09-23(f5006511 屏幕重放实测,50 列):swarm / goal 运行态 footer
    // 此前整行失配(双 badge + 窄终端截断)—— permission / model 全 None。
    // 修复后 permission 恢复;模型可见性取决于终端宽度(截断到 `K3 thi…`
    // 时 model 可解析、thinking 档位丢失;模型段完全省略时 model 走绑定兜底)。
    #[test]
    fn parse_ui_status_kimi2_goal_and_swarm_frames() {
        let w = watcher();
        // 单 badge + goal + 模型截断(窄终端实测帧)
        let st = w
            .parse_ui_status("kimi-code", &framed(KIMI2_WORKING_GOAL))
            .unwrap();
        assert_eq!(st.permission.as_deref(), Some("never ask"));
        assert_eq!(st.model.as_deref(), Some("K3"));
        assert!(st.thinking.is_none(), "档位被截断,信息不在屏上");
        assert_eq!(st.context_pct, Some(20));
        assert_eq!(st.context_detail.as_deref(), Some("201k/1M"));
        // swarm 双 badge + 模型段完全省略(真实字节流提取帧;帧内无
        // context 行 —— 真实帧 footer 即屏尾)
        let st = w
            .parse_ui_status("kimi-code", &framed(KIMI2_WORKING_SWARM))
            .unwrap();
        assert_eq!(st.permission.as_deref(), Some("never ask"));
        assert!(st.model.is_none() && st.thinking.is_none());
        assert!(st.context_pct.is_none());
        // goal 槽被截断、闭合 `]` 缺位(50 列真实终帧,原始字节流
        // `… 1 turn…`):permission 收尾的 `\]?` 是这条形态的唯一支撑,
        // 此处钉住 —— model / thinking 被截掉,留 None
        let st = w
            .parse_ui_status(
                "kimi-code",
                &framed(" Never Ask swarm  [goal ● active · 1h13m · 1 turn…"),
            )
            .unwrap();
        assert_eq!(st.permission.as_deref(), Some("never ask"));
        assert!(st.model.is_none() && st.thinking.is_none());
        // 宽终端双 badge 完整形态(帧同构重建,仅 badge 组合不同):
        // model / thinking 一并恢复
        let wide =
            " Never Ask swarm  [goal ● active · 24m · 1 turn]  K3 thinking: high  /p\n context: 3%";
        let st = w.parse_ui_status("kimi-code", &framed(wide)).unwrap();
        assert_eq!(st.permission.as_deref(), Some("never ask"));
        assert_eq!(st.model.as_deref(), Some("K3"));
        assert_eq!(st.thinking.as_deref(), Some("high"));
        // 0.39 时代单空格形态(`auto K3 thinking: high`)不被第二 badge 槽
        // 破坏 —— 回归钉死
        let legacy = "auto K3 thinking: high  [2 tasks running]  …/proj\ncontext: 13% (132k/1M)";
        let st = w.parse_ui_status("kimi-code", &framed(legacy)).unwrap();
        assert_eq!(st.permission.as_deref(), Some("auto"));
        assert_eq!(st.model.as_deref(), Some("K3"));
        assert_eq!(st.thinking.as_deref(), Some("high"));
    }

    #[test]
    fn parse_ui_status_claude_permission_and_codex_model() {
        let w = watcher();
        // claude-code:⏵⏵ <mode> mode(实测帧 CLAUDE_IDLE_REAL)
        let st = w
            .parse_ui_status("claude-code", &framed(CLAUDE_IDLE_REAL))
            .unwrap();
        assert_eq!(st.permission.as_deref(), Some("auto"));
        assert!(st.model.is_none() && st.thinking.is_none() && st.context_pct.is_none());
        // 帧同构重建:accept edits / plan 变体(同一状态行 widget,仅
        // 模式文案不同,证据 = docs/agents/claude-code/INDEX.md 模式循环)
        let edits = "❯ \n  ⏵⏵ accept edits mode on (shift+tab to cycle)";
        assert_eq!(
            w.parse_ui_status("claude-code", &framed(edits))
                .unwrap()
                .permission
                .as_deref(),
            Some("accept edits")
        );
        // codex:空闲状态行 `<model> · <cwd>`(catalog 注释 2026-09-08 实测)
        let codex_idle = "› Ask Codex to do anything\n\ngpt-5.5 · ~/proj";
        let st = w.parse_ui_status("codex", &framed(codex_idle)).unwrap();
        assert_eq!(st.model.as_deref(), Some("gpt-5.5"));
        assert!(st.permission.is_none() && st.context_pct.is_none());
    }

    #[test]
    fn parse_ui_status_codex_real_idle_frame_with_effort_token() {
        // v2.3.5 review MAJOR-1:真实帧(CODEX_IDLE_REAL,2026-09-08 实测)
        // 模型名与 ` · ` 之间有 reasoning effort 槽(`gpt-5-codex default ·
        // /path`)—— 正则必须剥掉 effort token,捕获模型名而不是 `default`。
        let w = watcher();
        let st = w
            .parse_ui_status("codex", &framed(CODEX_IDLE_REAL))
            .unwrap();
        assert_eq!(st.model.as_deref(), Some("gpt-5-codex"));
        assert!(st.thinking.is_none() && st.permission.is_none());
    }

    #[test]
    fn parse_ui_status_codex_provider_model_display_shapes() {
        let w = watcher();
        for (frame, expected_model) in [
            (
                "› Ask Codex to do anything\n\n  DeepSeek-offical (deepseek-flash) default · ~/proj",
                "DeepSeek-offical (deepseek-flash)",
            ),
            (
                "› Ask Codex to do anything\n\n  DeepSeek-offical (deepseek-flash) · ~/proj",
                "DeepSeek-offical (deepseek-flash)",
            ),
            (
                "› Ask Codex to do anything\n\n  OpenAI ChatGPT 订阅(Codex) (gpt-6-astra) default · ~/proj",
                "OpenAI ChatGPT 订阅(Codex) (gpt-6-astra)",
            ),
            (
                "› Ask Codex to do anything\n\n  anthropic/claude-opus-4-6 high · ~/proj",
                "anthropic/claude-opus-4-6",
            ),
        ] {
            let st = w
                .parse_ui_status("codex", &framed(frame))
                .unwrap_or_else(|| panic!("应解析出 Codex 状态行模型: {frame}"));
            assert_eq!(
                st.model.as_deref(),
                Some(expected_model),
                "frame: {frame}"
            );
        }

        for prose in [
            "模型 · /path",
            "Some random prose here · /path",
            "gpt-5 (note) extra words here · /path",
        ] {
            assert!(
                w.parse_ui_status("codex", &framed(prose)).is_none(),
                "prose 行不得误判模型: {prose}"
            );
        }
    }

    #[test]
    fn parse_ui_status_kimi_prose_precision_baseline() {
        // kimi / claude 的行首自然语言 / 行文不误抓(v2.3.5 review
        // MINOR-1 / MINOR-2 的反向钉死:锚定后 prose 行不得命中)
        let w = watcher();
        assert!(w
            .parse_ui_status(
                "kimi-code",
                &framed("I would suggest thinking: low effort here\n K3 thinking: high  /p")
            )
            .is_some_and(|st| st.thinking.as_deref() == Some("high")));
        assert!(w
            .parse_ui_status(
                "kimi-code",
                &framed("I would suggest thinking: low effort here\ncontext: 1%")
            )
            .map(|st| st.thinking.is_none())
            .unwrap_or(true));
        assert!(w
            .parse_ui_status(
                "kimi-code",
                &framed("plan to add thinking support in phase 2\ncontext: 1%")
            )
            .map(|st| st.permission.is_none())
            .unwrap_or(true));
    }

    #[test]
    fn parse_ui_status_round2_prose_precision() {
        let w = watcher();
        // v2.3.5 round-2 review MINOR-1:行尾收尾的行文(`still thinking` /
        // `Keep thinking`)不得误抓模型 —— 收尾必须是 `: 档位` / 两空格槽 /
        // 截断梯(`thi…`,2026-09-23 三选一;真实 footer 后面恒有槽位 /
        // padding)。
        assert!(w
            .parse_ui_status("kimi-code", &framed("still thinking"))
            .is_none());
        assert!(w
            .parse_ui_status("kimi-code", &framed("Keep thinking"))
            .is_none());
        // 2026-09-23:截断梯(`thi…` 等)刻意不含完整 `thinking` 词 ——
        // 带省略号的行文与 2.x spinner 行(`⠋ thinking…`,无模型名)都
        // 不误抓模型
        assert!(w
            .parse_ui_status("kimi-code", &framed("Still thinking…"))
            .is_none());
        assert!(w
            .parse_ui_status("kimi-code", &framed(" ⠋ thinking…"))
            .is_none());
        // v2.3.5 round-2 review MINOR-2:`\w` 是 Unicode 感知,CJK 行文
        // 不得命中(token 字符集已收紧为 ASCII)。
        assert!(w
            .parse_ui_status("kimi-code", &framed("思考 thinking"))
            .is_none());
        assert!(w
            .parse_ui_status("codex", &framed("模型 · /path"))
            .is_none());
        // v2.3.5 round-2 review MINOR-5:context 明细组不跨行(`[^)\n]+`)
        // —— 明细括号未闭合时不得吞进下一行内容。
        let st = w
            .parse_ui_status(
                "kimi-code",
                &framed(" K3 thinking: high  /p\n context: 3% (0/1M\nnext)"),
            )
            .unwrap();
        assert_eq!(st.context_pct, Some(3));
        assert!(st.context_detail.is_none());
        // round-2 review MINOR-3/MINOR-4 的残余误报现状(钉死;接受理由
        // 见 catalog kimi status_patterns 块尾注释 —— 展示层 best-effort,
        // 误报只影响侧栏卡片)。2026-09-23:MINOR-3 的
        // `plan foo thinking about it` 已被 permission 收尾收紧收敛
        // (裸 `thinking\b` → 与 model 同款的 `: 档位` / 两空格槽 /
        // 截断梯收尾),全段无命中返回 None。
        assert!(w
            .parse_ui_status("kimi-code", &framed("plan foo thinking about it"))
            .is_none());
        // `note thinking: high risk` 与无 badge 的真实 footer 不可区分,
        // model / thinking 仍命中(permission 走 manual 兜底)。
        let st = w
            .parse_ui_status("kimi-code", &framed("note thinking: high risk"))
            .unwrap();
        assert_eq!(st.model.as_deref(), Some("note"));
        assert_eq!(st.thinking.as_deref(), Some("high"));
        assert_eq!(st.permission.as_deref(), Some("manual"));
    }

    #[test]
    fn status_update_emits_on_first_parse_and_change_only() {
        let mut w = watcher();
        // 首轮观察:解析得出即全量发一条
        let evts = w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE_REAL)]);
        assert!(
            matches!(&evts[..], [InteractionEvent::StatusUpdate { tab_id, agent_id, status }]
                if tab_id == "t1" && agent_id == "kimi-code"
                    && status.model.as_deref() == Some("K3")
                    && status.permission.as_deref() == Some("manual")),
            "首轮应发 StatusUpdate: {evts:?}"
        );
        // 值不变:静止期间不再发
        assert!(w
            .poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE_REAL)])
            .is_empty());
        // 值变化(context% / 权限前缀变了):再发一条
        let evts = w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE_TASKS_RUNNING)]);
        assert!(
            matches!(&evts[..], [InteractionEvent::StatusUpdate { status, .. }]
                if status.permission.as_deref() == Some("auto")
                    && status.context_pct == Some(13)),
            "变化应再发: {evts:?}"
        );
        // 状态行滚出尾部(Some→None):不发事件、不清缓存;恢复同值也不重发
        assert!(w
            .poll(&[obs("t1", Some("kimi-code"), STATIC_NO_PROMPT)])
            .is_empty());
        assert!(w
            .poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE_TASKS_RUNNING)])
            .is_empty());
        // 前台退出(连续 2 轮 None 去抖后):缓存清掉, agent 回来重发全量
        w.poll(&[obs("t1", None, STATIC_NO_PROMPT)]);
        let evts = w.poll(&[obs("t1", None, STATIC_NO_PROMPT)]);
        assert!(matches!(&evts[..], [InteractionEvent::AgentExited { .. }]));
        let evts = w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE_REAL)]);
        assert!(evts
            .iter()
            .any(|e| matches!(e, InteractionEvent::StatusUpdate { .. })));
    }

    #[test]
    fn idle_excerpt_prefers_content_above_input_box() {
        // 2026-09-01:idle 摘要取输入框上方的实质输出(agent 最后说了什么),
        // 而不是尾部恒定的输入框边框 + 模型状态行 + context 行。
        let w = watcher();
        let tail = "⏺ 已生成 AGENTS.md(42 行)\n\n╭──────────────────────────────────────────╮\n│ >                                                                        │\n╰──────────────────────────────────────────╯\nauto K3 thinking: high  …/proj\ncontext: 16% (154k/1M)";
        let excerpt = w.idle_excerpt("kimi-code", &framed(tail));
        assert!(excerpt.contains("已生成 AGENTS.md"), "got {excerpt:?}");
        assert!(!excerpt.contains("context:"), "got {excerpt:?}");
        assert!(!excerpt.contains('╰'), "got {excerpt:?}");
        // 定位不到输入框(非空闲画面)→ 回退尾部摘要
        assert_eq!(
            w.idle_excerpt("kimi-code", &framed(STATIC_NO_PROMPT)),
            InteractionWatcher::excerpt(STATIC_NO_PROMPT)
        );
        // 输入框上方只有边框线 → 回退尾部摘要
        let chrome_only = "╭──────╮\n│ >    │\n╰──────╯\nstatus";
        assert_eq!(
            w.idle_excerpt("kimi-code", &framed(chrome_only)),
            "│ >    │ / ╰──────╯ / status"
        );
        // 无 idle_patterns 的 agent → 回退
        assert_eq!(
            w.idle_excerpt("no-such-agent", &framed(tail)),
            InteractionWatcher::excerpt(tail)
        );
    }

    // 真实捕获的 claude-code inline TUI 空闲帧(2026-08-21 实测 PTY 流):
    // 分隔线行 + recap 提示行 + 输入行 `❯ ` + 状态行 `⏵⏵ auto mode …`。
    // idle_patterns 的 `(?m)^\s*❯\s*$` 必须命中输入行;右侧临时通知
    // (Update installed 等)在空闲画面里会消失,不影响稳定判定。
    const CLAUDE_IDLE_REAL: &str =
        "──────────────────────────────────────────────────────────\n  的设计文档。下一步：告诉我你想做什么。\n\n──────────────────────────────────────────────────────────\n❯ \n──────────────────────────────────────────────────────────\n  ⏵⏵ auto mode on (shift+tab to cycle) · ← for agents";

    #[test]
    fn busy_to_idle_matches_real_claude_code_frame() {
        let mut w = watcher();
        w.poll(&[obs("t1", Some("claude-code"), KIMI_BUSY_A)]);
        // 首轮解析状态行(⏵⏵ auto mode)带一条 StatusUpdate,滤掉
        assert!(
            drop_status(w.poll(&[obs("t1", Some("claude-code"), CLAUDE_IDLE_REAL)])).is_empty()
        );
        for _ in 0..3 {
            assert!(w
                .poll(&[obs("t1", Some("claude-code"), CLAUDE_IDLE_REAL)])
                .is_empty());
        }
        let evts = w.poll(&[obs("t1", Some("claude-code"), CLAUDE_IDLE_REAL)]);
        assert!(
            matches!(&evts[..], [InteractionEvent::Idle { .. }]),
            "claude-code 真实空闲帧必须触发 Idle: {evts:?}"
        );
    }

    // 真实捕获的 opencode alt-screen TUI 空闲帧(2026-08-21 实测 PTY 流):
    // 消息列表(左边框 ┃)+ 输入框(底边 `╹▀▀▀…`,框内状态行)+ 底部状态栏
    // (`… ctrl+p commands`)。idle_patterns 的 `(?m)^\s*╹▀` 命中输入框底边。
    const OPENCODE_IDLE_REAL: &str =
        "  ┃\n  ┃  hi\n  ┃\n  ┃  Build · DeepSeek V4 Flash (2x usage)\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n   /Users/example/Downloads/github/example-project    8.5K (1%) · $0.00  ctrl+p commands";

    #[test]
    fn busy_to_idle_matches_real_opencode_frame() {
        let mut w = watcher();
        w.poll(&[obs("t1", Some("opencode"), KIMI_BUSY_A)]);
        // 2026-11-24 review(N1):Empty 只在盒区有结构边界证据时可证 ——
        // 原 2026-08-21 捕获帧的消息区与输入框同属一个 ┃ 行块(无分界),
        // 任何光标位置都判 Unknown/NonEmpty,报不出 Idle。本用例改用
        // 「消息区与输入框之间有非框线分隔行」的同形态帧(状态行内容 /
        // 底边 / footer 均取自真实捕获),光标在框内空白内容行(row 2):
        // 这是不靠「光标压在 footer/底边上」能诚实拿到的 Empty。
        // N2 未决项:真实 CLI 空输入框的光标行位待 kaya-verify 验收。
        let idle = || obs_cursor("t1", Some("opencode"), OPENCODE_IDLE_BOUNDED, 2);
        // 2026-09-23 起 opencode 配了 status_patterns,真实帧首轮会带一条
        // StatusUpdate(状态行解析)— 与本测试的 idle 迁移断言正交,滤掉。
        assert!(drop_status(w.poll(&[idle()])).is_empty());
        for _ in 0..3 {
            assert!(w.poll(&[idle()]).is_empty());
        }
        let evts = w.poll(&[idle()]);
        assert!(
            matches!(&evts[..], [InteractionEvent::Idle { .. }]),
            "opencode 真实形态空闲帧(盒区边界可证)必须触发 Idle: {evts:?}"
        );
    }

    // 2026-09-23(opencode 1.18.32 真实捕获,pty.fork + 屏幕还原,120 列):
    // 状态行 = 输入框内最后一格内容,紧随底边 `╹▀` ——
    // `Build · <model> <provider> · <variant>`(variant = `ctrl+t` 循环的
    // 模型变体)。status_patterns 三段(permission/model/thinking)由
    // 「状态行 + 下一行是底边」结构锚定。以下 5 行为还原屏幕输入框区的
    // 字节级原文(含 23 空格行首 padding;上方消息区略)。
    const OPENCODE_STATUS_REAL: &str =
        "                       ┃\n                       ┃  Ask anything… \"Fix a TODO in the codebase\"\n                       ┃\n                       ┃  Build · DeepSeek V4.1 Flash OpenCode Go · max\n                       ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀";

    // 同批捕获的会话视图(170 列)输入框区字节级原文(状态行 + 底边):
    // 无 variant;状态行同行右侧叠着侧栏 / 右对齐内容(此处为 cwd)——
    // model 段必须吸收「两空格以上 + 行内容」并 trim。
    const OPENCODE_STATUS_SESSION_REAL: &str = "  ┃  Build · DeepSeek V4.1 Flash OpenCode Go                                                                                      /private/tmp/opencode-probe\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀";

    // 2026-09-23:opencode 状态行三段解析(证据见 catalog 条目注释)。
    // context 在 1.18.32 移入会话右侧栏顶部(窄终端不渲染,不在尾部
    // 15 行窗口内),解析不到 —— 留空由卡片隐藏该段。
    #[test]
    fn parse_ui_status_opencode_status_line() {
        let w = watcher();
        // 空闲首页真实帧:三段全解析(permission 捕获 titlecase,
        // parse_ui_status 统一 lower)
        let st = w
            .parse_ui_status("opencode", &framed(OPENCODE_STATUS_REAL))
            .unwrap();
        assert_eq!(st.permission.as_deref(), Some("build"));
        assert_eq!(st.model.as_deref(), Some("DeepSeek V4.1 Flash OpenCode Go"));
        assert_eq!(st.thinking.as_deref(), Some("max"));
        assert!(st.context_pct.is_none());
        // 会话视图真实帧:无 variant + 行尾叠侧栏内容 → model 吸收并 trim
        let st = w
            .parse_ui_status("opencode", &framed(OPENCODE_STATUS_SESSION_REAL))
            .unwrap();
        assert_eq!(st.permission.as_deref(), Some("build"));
        assert_eq!(st.model.as_deref(), Some("DeepSeek V4.1 Flash OpenCode Go"));
        assert!(st.thinking.is_none());
        // `auto` 徽标与 Plan 模式(帧同构重建;证据 = 组件源码
        // `<Agent> [auto] · <model> <provider> [· <variant>]`)
        let st = w
            .parse_ui_status(
                "opencode",
                &framed("  ┃  Build auto · K2.5 (kaya) · high\n  ╹▀▀"),
            )
            .unwrap();
        assert_eq!(st.permission.as_deref(), Some("build"));
        assert_eq!(st.model.as_deref(), Some("K2.5 (kaya)"));
        assert_eq!(st.thinking.as_deref(), Some("high"));
        let st = w
            .parse_ui_status(
                "opencode",
                &framed("  ┃  Plan · DeepSeek V4.1 Flash OpenCode Go\n  ╹▀▀"),
            )
            .unwrap();
        assert_eq!(st.permission.as_deref(), Some("plan"));
        assert_eq!(st.model.as_deref(), Some("DeepSeek V4.1 Flash OpenCode Go"));
        assert!(st.thinking.is_none());
        // 结构锚定:消息区同形文本(不紧贴底边)不误抓
        assert!(w
            .parse_ui_status(
                "opencode",
                &framed("Build · not a status line\nsome message\n")
            )
            .is_none());
        // 结构锚定收严:同形行与底边隔一行(非紧邻)也不命中 —— 底边
        // 必须是状态行的下一行
        assert!(w
            .parse_ui_status(
                "opencode",
                &framed("  ┃  Build · not a status line\n  ┃  some message\n  ╹▀▀")
            )
            .is_none());
        // 旧 0.3.x 空闲帧(OPENCODE_IDLE_REAL)best-effort:build/model 仍解析
        // (模型段带旧式后缀),旧 footer 的 context(`8.5K (1%)`)不再兼容
        let st = w
            .parse_ui_status("opencode", &framed(OPENCODE_IDLE_REAL))
            .unwrap();
        assert_eq!(st.permission.as_deref(), Some("build"));
        assert_eq!(st.model.as_deref(), Some("DeepSeek V4 Flash (2x usage)"));
        assert!(st.thinking.is_none() && st.context_pct.is_none());
    }

    // 2026-11-12(controller run 9f14505e7887,52 列 dev 验收窗格字节级真机
    // 帧,opencode 1.19.5):「长模型锚点 + variant」状态下 opencode 进入
    // 紧凑分隔形态 —— 第一个 `·` 前保留一个空格、后被压掉(`Build` col
    // 6-10 / space col 11 / `·` col 12 / model col 13),variant 前的第二
    // 个 `·` 仍是 ` · ` 间隔。旧 status_patterns 要求 `·` 两侧都有空白
    // → 三段全失配(apply 中途状态栏整行失明 → 逐键读回 verify_failed,
    // 后续独立字段场景零键 verify_failed)。结构锚(状态行下一行是输入框
    // 底边 `╹▀`)不变,只放宽 `·` 两侧空白容忍度。
    #[test]
    fn parse_ui_status_opencode_squeezed_separator_real_frame() {
        let w = watcher();
        // 紧凑 + variant(真机帧逐字):
        let st = w
            .parse_ui_status(
                "opencode",
                &framed("  ┃  Build ·isolated mock (live-a) kaya · medium\n  ╹▀▀▀"),
            )
            .unwrap();
        assert_eq!(st.permission.as_deref(), Some("build"));
        assert_eq!(st.model.as_deref(), Some("isolated mock (live-a) kaya"));
        assert_eq!(st.thinking.as_deref(), Some("medium"));
        // 紧凑无 variant(同一真机帧去掉 variant 段):
        let st = w
            .parse_ui_status(
                "opencode",
                &framed("  ┃  Build ·isolated mock (live-a) kaya\n  ╹▀▀"),
            )
            .unwrap();
        assert_eq!(st.permission.as_deref(), Some("build"));
        assert_eq!(st.model.as_deref(), Some("isolated mock (live-a) kaya"));
        assert!(st.thinking.is_none());
        // 结构锚定不松:消息区同形文本(不紧贴底边)仍全不命中。
        assert!(w
            .parse_ui_status(
                "opencode",
                &framed("Build ·isolated mock (live-a) kaya\nsome message\n")
            )
            .is_none());
    }

    // 2026-11-12(controller run 17f489ce05b5,opencode 1.19.5 字节级真机帧):
    // 紧凑布局的第二种形态 —— 状态行与输入框底边之间多一**空 `┃` 行**
    // (`<17,3>┃` + 行尾 padding,底边降到 row 18)。第一键 high / 第二键
    // low 的读回都成功(字节序列 `· high` ×10 → `low`),第三键 medium 的
    // 重绘落入该形态 → 结构锚(状态行下一行必须是底边)失配 → 整行失明
    // → thinking 与 permission(零键)双双 verify_failed。结构锚放宽为
    // 「状态行与底边之间至多一**仅含左边框的空白行**」,消息区误报面
    // 不变(负例锁死:隔行有内容 / 两个空行 / 两空行夹内容全不命中)。
    #[test]
    fn parse_ui_status_opencode_compact_empty_row_real_frame() {
        let w = watcher();
        // 紧凑 + 空 `┃` 行 + variant(本 run 真机帧逐字重建):
        let st = w
            .parse_ui_status(
                "opencode", &framed("  ┃  Build ·isolated mock (live-a) kaya · medium    \n  ┃                                                \n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀"))
            .unwrap();
        assert_eq!(st.permission.as_deref(), Some("build"));
        assert_eq!(st.model.as_deref(), Some("isolated mock (live-a) kaya"));
        assert_eq!(st.thinking.as_deref(), Some("medium"));
        // 紧凑 + 空 `┃` 行、无 variant:
        let st = w
            .parse_ui_status(
                "opencode",
                &framed("  ┃  Build ·isolated mock (live-a) kaya\n  ┃  \n  ╹▀▀▀"),
            )
            .unwrap();
        assert_eq!(st.permission.as_deref(), Some("build"));
        assert_eq!(st.model.as_deref(), Some("isolated mock (live-a) kaya"));
        assert!(st.thinking.is_none());
        // 结构锚不松:隔行有内容 / 两个空 `┃` 行 / 两空行夹内容全不命中。
        for frame in [
            "  ┃  Build · not a status line\n  ┃  some message\n  ╹▀▀",
            "  ┃  Build · isolated mock (live-a) kaya\n  ┃\n  ┃\n  ╹▀▀",
            "  ┃  Plan · whatever\n  ┃\n  ┃  x\n  ╹▀▀",
        ] {
            assert!(
                w.parse_ui_status("opencode", &framed(frame)).is_none(),
                "结构锚外推不得命中: {frame:?}"
            );
        }
    }

    // 真实捕获的 opencode alt-screen TUI 权限审批弹窗帧(2026-08-21 实测:
    // python pty.fork 起 opencode,项目内 opencode.json 置 {"permission":
    // {"bash":"ask"}},令其跑 `ls -la` 触发弹窗,原始 PTY 流经 @xterm/headless
    // 还原后取尾部 15 行):弹窗 = `△ Permission required` + `# Shell command`
    // + `$ <cmd>` + 选项行 + 快捷键 footer。选项是 ⇆ 选择式(非数字编号),
    // menu_options 解析为空属预期(前端退化为聚焦/忽略按钮)。
    const OPENCODE_APPROVAL_REAL: &str = "\n\n\n\n\n  ┃\n  ┃  △ Permission required\n  ┃    # Shell command\n  ┃\n  ┃  $ ls -la\n  ┃\n  ┃\n  ┃   Allow once   Allow always   Reject                                 ctrl+f fullscreen  ⇆ select  enter confirm\n  ┃\n";

    #[test]
    fn opencode_approval_frame_waits_then_resolves() {
        let mut w = watcher();
        // 审批弹窗 → Waiting;同内容再 poll 不重复发
        let evts = w.poll(&[obs("t1", Some("opencode"), OPENCODE_APPROVAL_REAL)]);
        assert!(
            matches!(&evts[..], [InteractionEvent::Waiting { tab_id, agent_id, .. }] if tab_id == "t1" && agent_id == "opencode"),
            "opencode 真实审批帧必须触发 Waiting: {evts:?}"
        );
        assert!(w
            .poll(&[obs("t1", Some("opencode"), OPENCODE_APPROVAL_REAL)])
            .is_empty());
        // 弹窗消失(用户处理完回到空闲画面)→ Resolved(状态行同时解析出
        // build/model,带一条 StatusUpdate,滤掉)
        let evts = drop_status(w.poll(&[obs("t1", Some("opencode"), OPENCODE_IDLE_REAL)]));
        assert!(matches!(&evts[..], [InteractionEvent::Resolved { tab_id }] if tab_id == "t1"));
    }

    #[test]
    fn opencode_approval_and_idle_frames_do_not_cross_fire() {
        let mut w = watcher();
        // 交叉 false-positive 检查:空闲帧不命中 interaction_patterns
        // (永不 Waiting);审批弹窗静止多轮也不误报 Idle(弹窗期 idle
        // 检测被 waiting 抑制,且弹窗尾部不含 `╹▀` / `ctrl+p commands`)。
        // (空闲帧首轮带状态行解析的 StatusUpdate,滤掉。)
        assert!(drop_status(w.poll(&[obs("t1", Some("opencode"), OPENCODE_IDLE_REAL)])).is_empty());
        w.poll(&[obs("t1", Some("opencode"), OPENCODE_APPROVAL_REAL)]);
        for _ in 0..6 {
            assert!(w
                .poll(&[obs("t1", Some("opencode"), OPENCODE_APPROVAL_REAL)])
                .is_empty());
        }
        // 非数字菜单:menu_options 解析为空(前端退化为聚焦/忽略按钮)
        let w2 = watcher();
        assert!(w2
            .menu_options("opencode", &framed(OPENCODE_APPROVAL_REAL))
            .is_empty());
    }

    #[test]
    fn activity_after_idle_rearms_detection() {
        let mut w = watcher();
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)]);
        for _ in 0..5 {
            w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE)]);
        } // 发过一次
          // 画面重新变化(新一轮任务)→ 再次静止后应能再发
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_B)]);
        for _ in 0..4 {
            assert!(w
                .poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE)])
                .is_empty());
        }
        let evts = w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE)]);
        assert!(matches!(&evts[..], [InteractionEvent::Idle { .. }]));
    }

    #[test]
    fn idle_to_busy_emits_busy_once() {
        // 监控闭环(2026-08-21):报过 Idle 之后画面再变 = 对方开始/继续
        // 处理,发一次 Busy;持续 busy 中不重复发;从未报过 Idle 的活动
        // 也不发(避免 watcher 启动首轮刷屏)。
        // 注意:画面变化可能来自「用户自己在输入框打字」而非对方开工
        // —— 本迁移只保证「报过空闲后画面动了」,不区分动作主体(见
        // poll 里 Busy 发射处的注释),前端 60s 冷却限频,无放大风险。
        let mut w = watcher();
        // 从未 idle 过的忙碌:不发 Busy
        assert!(w
            .poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)])
            .is_empty());
        assert!(w
            .poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_B)])
            .is_empty());
        // 转空闲并报出 Idle
        for _ in 0..4 {
            w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE)]);
        }
        let evts = w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE)]);
        assert!(matches!(&evts[..], [InteractionEvent::Idle { .. }]));
        // 画面再变(idle→busy 迁移):发一次 Busy
        let evts = w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)]);
        assert!(
            matches!(&evts[..], [InteractionEvent::Busy { tab_id, agent_id, .. }] if tab_id == "t1" && agent_id == "kimi-code"),
            "idle 后画面再变应发一次 Busy: {evts:?}"
        );
        // 持续 busy:不再发
        assert!(w
            .poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_B)])
            .is_empty());
        assert!(w
            .poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)])
            .is_empty());
        // 再次空闲→再次忙碌:迁移对可重复
        for _ in 0..5 {
            w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE)]);
        }
        let evts = w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_B)]);
        assert!(matches!(&evts[..], [InteractionEvent::Busy { .. }]));
    }

    #[test]
    fn busy_event_carries_activity_excerpt() {
        // 2026-09-17 运行中 agent 可辨识性:Busy 迁移携带当时的画面摘要
        // —— 侧栏卡片 / @ 菜单对 running 态要展示「正在做什么」概况,
        // 此前 Busy 无 excerpt,running 卡片只能留白。摘要语义 = 开工
        // 那一刻屏幕上的最近内容(通常是刚提交的指令 / 首个动作),
        // 不是持续刷新的实况。
        let mut w = watcher();
        // 先报出 Idle(armed → reported)
        for _ in 0..5 {
            w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE)]);
        }
        let busy_tail = "…\n  修复 install 降级链\n  ⠋ deepseek-v4-flash thinking\n";
        let evts = w.poll(&[obs("t1", Some("kimi-code"), busy_tail)]);
        match &evts[..] {
            [InteractionEvent::Busy {
                tab_id,
                agent_id,
                excerpt,
            }] => {
                assert_eq!(tab_id, "t1");
                assert_eq!(agent_id, "kimi-code");
                assert!(
                    excerpt.contains("修复 install 降级链"),
                    "Busy 应携带画面摘要: {excerpt:?}"
                );
            }
            other => panic!("expected Busy with excerpt, got {other:?}"),
        }
    }

    // ---- resize 代际(2026-09-17,E19 修复)----
    // 黑盒缺陷 E19:运行中 agent 的 tab 画面无实际变化时状态在「空闲 /
    // 运行中」间来回切换;窗口 resize 或侧栏开合触发 vt100 set_size 重排
    // + TUI 收 SIGWINCH 重绘,换行位置变化使 tail hash 改变,被当作
    // 「画面动了 = 对方开工」误发 Busy,10s 静止后再误发 Idle,每个迁移
    // 经前端各起一次 host 回合(resize 一次 ≥3 次自动回合)。
    // (2026-09-22 P0-1 起 Busy 不再起 host 回合、只做事实记录;误发
    // Idle 仍起回合,且误发 Busy 会翻转侧栏状态,本组测试的拦截语义
    // 不变。)

    /// 重排后的空闲帧变体:与 KIMI_IDLE 语义相同(hash 不同)、仍命中
    /// idle_patterns 的 `│\s*>\s*│`(模拟 resize 后换行/框宽变化)。
    const KIMI_IDLE_REWIDE: &str =
        "…\n ╭──────╮\n │ >    │\n ╰──────╯\n  deepseek-v4-flash\n  thinking\n";

    #[test]
    fn resize_reflow_after_idle_emits_neither_busy_nor_idle() {
        let mut w = watcher();
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)]); // 基线
                                                              // 报出 Idle(idle_reported = true)
        for _ in 0..4 {
            w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE)]);
        }
        assert!(matches!(
            &w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE)])[..],
            [InteractionEvent::Idle { .. }]
        ));
        // resize(窗口拖动 / 侧栏开合):代际 0→1,tail 因重排变化 ——
        // 不得发 Busy(不是对方开工)
        let evts = w.poll(&[obs_gen("t1", Some("kimi-code"), KIMI_IDLE_REWIDE, 1)]);
        assert!(evts.is_empty(), "resize 重排不得发 Busy: {evts:?}");
        // 拖动中连续多次 resize(代际与 tail 每轮都变):全程静默
        let evts = w.poll(&[obs_gen("t1", Some("kimi-code"), KIMI_IDLE, 2)]);
        assert!(evts.is_empty(), "连续 resize 第 2 轮不得发事件: {evts:?}");
        let evts = w.poll(&[obs_gen("t1", Some("kimi-code"), KIMI_IDLE_REWIDE, 3)]);
        assert!(evts.is_empty(), "连续 resize 第 3 轮不得发事件: {evts:?}");
        // resize 落定:新布局画面稳定多轮 —— idle_reported 未被推翻、
        // idle_armed 未被置位,不得重发 Idle(同一段空闲只报一次)
        for _ in 0..8 {
            let evts = w.poll(&[obs_gen("t1", Some("kimi-code"), KIMI_IDLE_REWIDE, 3)]);
            assert!(evts.is_empty(), "resize 后静止不得重发 Idle: {evts:?}");
        }
        // 真实内容变化(代际不变):正常发一次 Busy —— 监控闭环不失效
        let evts = w.poll(&[obs_gen("t1", Some("kimi-code"), KIMI_BUSY_A, 3)]);
        assert!(
            matches!(&evts[..], [InteractionEvent::Busy { tab_id, agent_id, .. }] if tab_id == "t1" && agent_id == "kimi-code"),
            "resize 后真实内容变化仍应发 Busy: {evts:?}"
        );
    }

    #[test]
    fn resize_during_activity_delays_but_preserves_idle_detection() {
        // resize 只把当轮按静止处理,不破坏 busy→idle 检测:活动期
        // (idle_armed 已置位)遭遇 resize 后,新布局画面重新稳定满
        // IDLE_THRESHOLD 轮仍正常报 Idle。
        let mut w = watcher();
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)]); // 基线 + arm
                                                              // resize:代际 0→1,tail 变为空闲帧 —— 当轮按静止(unchanged=0)
        assert!(w
            .poll(&[obs_gen("t1", Some("kimi-code"), KIMI_IDLE_REWIDE, 1)])
            .is_empty());
        // 之后代际不再变:unchanged 1..=3 不发,第 4 轮(unchanged=4)发 Idle
        for _ in 0..3 {
            assert!(w
                .poll(&[obs_gen("t1", Some("kimi-code"), KIMI_IDLE_REWIDE, 1)])
                .is_empty());
        }
        let evts = w.poll(&[obs_gen("t1", Some("kimi-code"), KIMI_IDLE_REWIDE, 1)]);
        assert!(
            matches!(&evts[..], [InteractionEvent::Idle { .. }]),
            "resize 后重新稳定达阈值应正常报 Idle: {evts:?}"
        );
    }

    #[test]
    fn first_observation_with_resize_gen_is_baseline_not_resize() {
        // tab 在 watcher 首轮观察之前就 resize 过(代际非 0):首轮是建
        // 基线,不算 resize 轮 —— 否则该 tab 永远无法 arm idle 检测。
        // (首轮状态行解析带一条 StatusUpdate,滤掉)
        let mut w = watcher();
        assert!(drop_status(w.poll(&[obs_gen("t1", Some("kimi-code"), KIMI_IDLE, 7)])).is_empty());
        for _ in 0..3 {
            assert!(w
                .poll(&[obs_gen("t1", Some("kimi-code"), KIMI_IDLE, 7)])
                .is_empty());
        }
        let evts = w.poll(&[obs_gen("t1", Some("kimi-code"), KIMI_IDLE, 7)]);
        assert!(
            matches!(&evts[..], [InteractionEvent::Idle { .. }]),
            "首轮非零代际不抑制 idle 检测: {evts:?}"
        );
    }

    #[test]
    fn inline_tui_end_to_end_via_history_live_snapshot() {
        // 2026-08-17 根因回归测试:kimi-code inline 渲染(无 ?1049h,
        // [2K 擦行整帧重画)。旧链 alt-only 快照 → 观测恒空;常驻网格
        // 修复后,history feed → live_snapshot → watcher 全链必须检出
        // 等待与 busy→idle。
        use crate::pty::history::TerminalHistoryEntry;
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        fn tail_of(text: &str, n: usize) -> String {
            let lines: Vec<&str> = text.lines().collect();
            lines[lines.len().saturating_sub(n)..].join("\n")
        }
        let mut entry = TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
        let mut w = watcher();
        // review 修复:闭包无捕获,不需要 mut。
        let snap_tail =
            |e: &TerminalHistoryEntry| tail_of(&e.live_snapshot().expect("live snapshot").text, 15);

        // 1) 空闲帧(inline 重画):连续 5 轮不变 → 第 5 轮发 Idle
        //    (首帧记 unchanged=0,故第 IDLE_THRESHOLD+1 轮触发)
        let idle_frame: &[u8] = b"\x1b[2K\xe2\x95\xad\xe2\x94\x80\xe2\x94\x80\xe2\x95\xae\r\n\x1b[2K\x1b[2K\xe2\x94\x82 > \xe2\x94\x82\r\n\x1b[2K\xe2\x95\xb0\xe2\x94\x80\xe2\x94\x80\xe2\x95\xaf\r\n\x1b[2KK3 thinking: high\r\n\x1b[2Kcontext: 0% (0/1M)\r\n\x1b[5A";
        let mut idle_seen = false;
        for _ in 0..6 {
            entry.feed(idle_frame);
            let tail = snap_tail(&entry);
            for evt in w.poll(&[obs("t1", Some("kimi-code"), &tail)]) {
                if matches!(evt, InteractionEvent::Idle { .. }) {
                    idle_seen = true;
                }
            }
        }
        assert!(idle_seen, "inline 空闲帧必须检出 busy→idle");

        // 2) 审批菜单帧(inline 重画)→ Waiting
        entry.feed(b"\x1b[2K\xe2\x96\xb6 Run this command?\r\n\x1b[2K\r\n\x1b[2K   $ ls src\r\n\x1b[2K\r\n\x1b[2K   \xe2\x96\xb6 1. Approve once\r\n\x1b[2K     2. Approve for this session\r\n\x1b[2K     3. Reject\r\n");
        let tail = snap_tail(&entry);
        let evts = w.poll(&[obs("t1", Some("kimi-code"), &tail)]);
        assert!(
            matches!(&evts[..], [InteractionEvent::Waiting { .. }]),
            "inline 审批菜单必须检出 Waiting: {evts:?}"
        );
    }

    #[test]
    fn menu_options_parses_kimi_approval_menu() {
        // 真实 kimi 审批菜单形态:▶ 选中符、`$ cmd` 行、footer、状态栏
        let tail = "…\n  ▶ Run this command?\n\n   $ git status --short\n\n   ▶ 1. Approve once\n     2. Approve for this session\n     3. Reject\n     4. Reject with feedback\n\n   ↑/↓ select · 1/2/3/4 choose · ↵ confirm\nK3 thinking: high  …/proj  v1.3.1 [+6]\ncontext: 3% (34.1k/1M)";
        let w = watcher();
        let opts = w.menu_options("kimi-code", &framed(tail));
        assert_eq!(
            opts,
            vec![
                MenuOption {
                    key: "1".into(),
                    label: "Approve once".into()
                },
                MenuOption {
                    key: "2".into(),
                    label: "Approve for this session".into()
                },
                MenuOption {
                    key: "3".into(),
                    label: "Reject".into()
                },
                MenuOption {
                    key: "4".into(),
                    label: "Reject with feedback".into()
                },
            ]
        );
    }

    // 2026-09-19 实测(kimi-code 0.39+):AskUserQuestion 问答面板帧(按
    // 真实屏幕重建)—— `? <问题>` prompt 行、`→ [1]` 选中行 + `[N]` 编号
    // 选项、描述续行(非编号,扫描跳过)、footer `↑↓ select … esc cancel`。
    // 此前无锚点,问答期间状态停在「运行中」(用户反馈:明显待决策却显示
    // 运行中)。
    const KIMI_QUESTION_REAL: &str = "…\nquestion\n\n? terminal 满屏(Chat 关闭)时,agent 状态栏怎么呈现?\n\n→ [1] 悬浮 rail + 抽屉 (Recommended)\n    左缘 20px rail 常驻,点击展开为浮层抽屉\n[2] 内联常驻面板\n    terminal 满屏时侧栏仍占左侧一块固定宽度\n[3] 仅 rail,不可展开\n    只显示数量/waiting 徽标\n\n↑↓ select  1-4 / ⏎ choose  ←/→/tab switch  esc cancel\nK3 thinking: high  …/proj  v2.3.5\ncontext: 11% (107k/1M)";

    #[test]
    fn kimi_question_panel_waits_then_resolves() {
        let mut w = watcher();
        // 先有活动基线(busy 帧)
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)]);
        // 问答面板 → Waiting(首轮状态行解析多带一条 StatusUpdate,
        // 滤掉);同内容再 poll 不重复发
        let evts = drop_status(w.poll(&[obs("t1", Some("kimi-code"), KIMI_QUESTION_REAL)]));
        assert!(
            matches!(&evts[..], [InteractionEvent::Waiting { tab_id, agent_id, .. }]
                if tab_id == "t1" && agent_id == "kimi-code"),
            "问答面板必须检出 Waiting: {evts:?}"
        );
        assert!(w
            .poll(&[obs("t1", Some("kimi-code"), KIMI_QUESTION_REAL)])
            .is_empty());
        // 面板消失(用户作答回到空闲画面)→ Resolved(状态行解析带一条
        // StatusUpdate,滤掉)
        let evts = drop_status(w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE)]));
        assert!(matches!(&evts[..], [InteractionEvent::Resolved { tab_id }] if tab_id == "t1"));
    }

    #[test]
    fn menu_options_parses_kimi_question_panel() {
        // `[N] label` 编号 + `→` 选中符;描述续行(缩进非编号)跳过;
        // prompt 行定位靠 `(?m)^\s*\? ` 模式(footer 在选项下方,锚它
        // 就扫不到编号序列 —— 这也是 catalog 里问题行锚点存在的理由)。
        let w = watcher();
        let opts = w.menu_options("kimi-code", &framed(KIMI_QUESTION_REAL));
        assert_eq!(
            opts,
            vec![
                MenuOption {
                    key: "1".into(),
                    label: "悬浮 rail + 抽屉 (Recommended)".into()
                },
                MenuOption {
                    key: "2".into(),
                    label: "内联常驻面板".into()
                },
                MenuOption {
                    key: "3".into(),
                    label: "仅 rail,不可展开".into()
                },
            ]
        );
        // 两位编号不收(写回键是单字符)
        assert!(w
            .menu_options("kimi-code", &framed("? q?\n[10] too many\n"))
            .is_empty());
    }

    #[test]
    fn menu_options_parses_claude_menu() {
        let tail =
            "…\nDo you want to proceed?\n  1. Yes\n  2. Yes, and don't ask again\n  3. No (esc)";
        let w = watcher();
        let opts = w.menu_options("claude-code", &framed(tail));
        assert_eq!(opts.len(), 3);
        assert_eq!(
            opts[0],
            MenuOption {
                key: "1".into(),
                label: "Yes".into()
            }
        );
    }

    #[test]
    fn menu_options_empty_when_no_prompt_or_no_numbered_block() {
        let w = watcher();
        // 无 prompt 行(idle 画面)
        assert!(w.menu_options("kimi-code", &framed(KIMI_IDLE)).is_empty());
        // prompt 在,但下面没有编号序列
        assert!(w
            .menu_options("kimi-code", &framed("Run this command?\n$ ls\n"))
            .is_empty());
        // opencode 的实测模式(△ Permission required …)不命中 kimi 的
        // prompt 行 → 定位不到 prompt,解析为空(per-agent 隔离)
        assert!(w
            .menu_options("opencode", &framed("Run this command?\n1. Yes\n"))
            .is_empty());
        // 编号不从 1 开始(选项行错位/残帧)→ 视为无效菜单,不给按钮
        assert!(w
            .menu_options(
                "kimi-code",
                &framed("Run this command?\n2. Approve for this session\n")
            )
            .is_empty());
    }

    #[test]
    fn waiting_tab_does_not_also_idle() {
        let mut w = watcher();
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)]);
        // 审批菜单静止 6 轮:只发一次 Waiting,不追加 Idle
        let first = w.poll(&[obs("t1", Some("kimi-code"), KIMI_APPROVAL)]);
        assert!(matches!(&first[..], [InteractionEvent::Waiting { .. }]));
        for _ in 0..6 {
            assert!(w
                .poll(&[obs("t1", Some("kimi-code"), KIMI_APPROVAL)])
                .is_empty());
        }
    }

    #[test]
    fn fresh_watcher_reports_current_waits() {
        // interaction_waiting_now 命令依赖的惯用法:全新 watcher(空状态)
        // 对当前观察 poll 一次,所有命中 interaction_patterns 的 tab 都
        // 迁移出 Waiting —— 即「此刻等待清单」,与常驻 watcher 的指纹无关。
        let mut w = watcher();
        // (KIMI_IDLE 帧状态行解析会多带一条 StatusUpdate,滤掉只看 Waiting)
        let evts = drop_status(w.poll(&[
            obs("t1", Some("kimi-code"), KIMI_APPROVAL),
            obs("t2", Some("kimi-code"), KIMI_IDLE),
            obs("t3", None, KIMI_APPROVAL), // 非白名单前台不报
        ]));
        assert_eq!(evts.len(), 1);
        assert!(matches!(&evts[..], [InteractionEvent::Waiting { tab_id, .. }] if tab_id == "t1"));
    }

    // 真实捕获的 codex 回合结束空闲帧(2026-09-08 实测,codex-cli 0.153.4
    // alt-screen TUI;python pty.fork 捕获 + @xterm/headless 还原。审批帧与
    // 本帧由本地 Responses-API stub 驱动真实 TUI 取得 —— 实测时本机
    // api.openai.com 不可达,模型后端是 stub,渲染与审批管线全是真 codex;
    // 同形态的首屏空闲帧另经真实登录态验证):尾部 = 消息 scrollback
    // (含 `◦ Running sleep 3` 审批残留 —— 故意保留,锁「scrollback 残留
    // 不挡 idle」)+ 输入行 `› Ask Codex to do anything`(空输入占位文本)
    // + 状态行 `<model> · <cwd>`。idle_patterns 的整行占位锚必须命中;
    // 等待模型时占位行也在屏上,但 `Working (Ns …)` 计时行每秒变,静止
    // 阈值拦下(故 codex 不配 busy_patterns,详见 catalog 条目注释)。
    const CODEX_IDLE_REAL: &str = "› list the files in this directory\n\n\n⚠ Model metadata for `gpt-5-codex` not found. Defaulting to fallback metadata; this can degrade performance and cause\n  issues.\n\n✔ You approved codex to run sleep 3 this time\n\n◦ Running sleep 3\n\n• Done. The sleep command finished.\n \n \n› Ask Codex to do anything\n \n  gpt-5-codex default · /private/tmp/codex-probe";

    #[test]
    fn busy_to_idle_matches_real_codex_frame() {
        let mut w = watcher();
        w.poll(&[obs("t1", Some("codex"), KIMI_BUSY_A)]);
        // 转空闲:第 1 次新 hash(状态行解析带一条 StatusUpdate,滤掉),
        // 再连续 3 次相同不发,第 4 次发 Idle
        assert!(drop_status(w.poll(&[obs("t1", Some("codex"), CODEX_IDLE_REAL)])).is_empty());
        for _ in 0..3 {
            assert!(w
                .poll(&[obs("t1", Some("codex"), CODEX_IDLE_REAL)])
                .is_empty());
        }
        let evts = w.poll(&[obs("t1", Some("codex"), CODEX_IDLE_REAL)]);
        assert!(
            matches!(&evts[..], [InteractionEvent::Idle { .. }]),
            "codex 真实空闲帧必须触发 Idle: {evts:?}"
        );
    }

    // 2026-11-04 捕获的 Codex CLI 0.166.0 真 TUI 尾帧:隔离临时
    // HOME / CODEX_HOME、--no-daemon --no-alt-screen,只连本机 Responses
    // stub,用户和助手正文均为合成的 PROBE_DONE,没有真实凭据或会话。
    // 原始 PTY 字节经 ScreenGrid(40×120)还原后取最后 15 行;仅将随机
    // 临时目录替换为 /private/tmp/codex-probe/project,保留换行与 footer。
    // 完成后仍有精确的 Ask Codex 占位行,不应为新版 CLI 猜测修改正则。
    const CODEX_IDLE_REAL_0166: &str = "  /model - choose what model and reasoning effort to use\n  /review - review any changes and find issues\n\n\n› Reply with PROBE_DONE only.\n\n\n• PROBE_DONE\n\n  Worked for <1s • 13:44\n \n \n› Ask Codex to do anything\n \n  gpt-5.4 default · /private/tmp/codex-probe/project  ⚠ 1 warning · f2 to view";
    const CODEX_BUSY_REAL_0166: &str = "  /status - show current session configuration\n  /permissions - choose what Codex is allowed to do\n  /model - choose what model and reasoning effort to use\n  /review - review any changes and find issues\n\n\n› Reply with PROBE_DONE only.\n\n \n• Working (0s • esc to interrupt)\n \n \n› Ask Codex to do anything\n \n  gpt-5.4 default · /private/tmp/codex-probe/project  ⚠ 1 warning · f2 to view";

    #[test]
    fn codex_0166_local_stub_busy_to_idle_reports_once() {
        let mut w = watcher();
        // 先建立已报空闲的基线,下一次真实画面变化才能观察到 Busy 迁移。
        for _ in 0..4 {
            assert!(
                drop_status(w.poll(&[obs("t1", Some("codex"), CODEX_IDLE_REAL_0166)])).is_empty()
            );
        }
        let evts = w.poll(&[obs("t1", Some("codex"), CODEX_IDLE_REAL_0166)]);
        assert!(matches!(&evts[..], [InteractionEvent::Idle { .. }]));

        let evts = w.poll(&[obs("t1", Some("codex"), CODEX_BUSY_REAL_0166)]);
        assert!(matches!(&evts[..], [InteractionEvent::Busy { .. }]));
        // 原始捕获只有 0s 帧;这里显式模拟每 2s 轮询时计时行推进。
        // 忙碌时占位行同样在屏上,持续变动的真实 Working 形态不能报 Idle。
        for seconds in [2, 4, 6, 8, 10, 12] {
            let busy = CODEX_BUSY_REAL_0166.replace("(0s", &format!("({seconds}s"));
            assert!(w.poll(&[obs("t1", Some("codex"), &busy)]).is_empty());
        }

        // 完成首帧记基线,随后 4 次相同观察才确认空闲(快档约 8–10s)。
        for _ in 0..4 {
            assert!(w
                .poll(&[obs("t1", Some("codex"), CODEX_IDLE_REAL_0166)])
                .is_empty());
        }
        let evts = w.poll(&[obs("t1", Some("codex"), CODEX_IDLE_REAL_0166)]);
        assert!(
            matches!(&evts[..], [InteractionEvent::Idle { tab_id, agent_id, excerpt }]
                if tab_id == "t1" && agent_id == "codex" && excerpt.contains("PROBE_DONE")),
            "新版完成帧应仅报告一次真实完成摘要: {evts:?}"
        );
        for _ in 0..6 {
            assert!(w
                .poll(&[obs("t1", Some("codex"), CODEX_IDLE_REAL_0166)])
                .is_empty());
        }
    }

    #[test]
    fn codex_0166_idle_anchor_does_not_override_approval_menu() {
        let mut w = watcher();
        // 刻意合成重叠观察:新版空闲锚 + 已有真实审批帧,不是新版菜单捕获。
        // 即使尾帧残留空闲占位行,菜单也必须优先,静止多轮不能误报完成。
        let overlap = format!("{CODEX_IDLE_REAL_0166}\n{CODEX_APPROVAL_REAL}");
        assert!(w.is_idle("codex", &framed(&overlap)));
        assert!(w.is_waiting("codex", &framed(&overlap)));
        let evts = drop_status(w.poll(&[obs("t1", Some("codex"), &overlap)]));
        assert!(matches!(&evts[..], [InteractionEvent::Waiting { .. }]));
        for _ in 0..6 {
            assert!(w.poll(&[obs("t1", Some("codex"), &overlap)]).is_empty());
        }
    }

    // 真实捕获的 codex 审批弹窗帧(2026-09-08 同批实测,来源同上):
    // `◦ Running <cmd>` + `Would you like to run the following command?`
    // + Environment/Reason + `$ <cmd>` + 数字选项(选中行前缀 `›` U+203A)
    // + footer `Press enter to confirm or esc to cancel`。弹窗顶替输入行,
    // 故 idle 锚此时不在屏上。
    const CODEX_APPROVAL_REAL: &str = "◦ Running sleep 25\n \n \n  Would you like to run the following command?\n \n  Environment: local\n \n  Reason: Need to create the probe file outside the sandbox.\n \n  $ sleep 25\n \n› 1. Yes, proceed (y)\n  2. Yes, and don't ask again for commands that start with `sleep 25` (p)\n  3. No, and tell Codex what to do differently (esc)\n \n  Press enter to confirm or esc to cancel";

    #[test]
    fn codex_approval_frame_waits_then_resolves() {
        let mut w = watcher();
        // 审批弹窗 → Waiting;同内容再 poll 不重复发
        let evts = w.poll(&[obs("t1", Some("codex"), CODEX_APPROVAL_REAL)]);
        assert!(
            matches!(&evts[..], [InteractionEvent::Waiting { tab_id, agent_id, .. }] if tab_id == "t1" && agent_id == "codex"),
            "codex 真实审批帧必须触发 Waiting: {evts:?}"
        );
        assert!(w
            .poll(&[obs("t1", Some("codex"), CODEX_APPROVAL_REAL)])
            .is_empty());
        // 弹窗消失(用户处理完回到空闲画面)→ Resolved(状态行首次解析
        // 带一条 StatusUpdate,滤掉)
        let evts = drop_status(w.poll(&[obs("t1", Some("codex"), CODEX_IDLE_REAL)]));
        assert!(matches!(&evts[..], [InteractionEvent::Resolved { tab_id }] if tab_id == "t1"));
    }

    #[test]
    fn menu_options_parses_codex_approval_menu() {
        // codex 数字菜单:选中行带 `›` 前缀(parse_option_line 2026-09-08
        // 起剥 ▶/❯/› 三种;不剥则编号从 2 开始、严格递增校验判空)。
        // 选项 2 的 label 超 60 字符被截断(防御超长行)。
        let w = watcher();
        let opts = w.menu_options("codex", &framed(CODEX_APPROVAL_REAL));
        assert_eq!(opts.len(), 3, "codex 菜单必须解析出 3 个选项: {opts:?}");
        assert_eq!(
            opts[0],
            MenuOption {
                key: "1".into(),
                label: "Yes, proceed (y)".into()
            }
        );
        assert_eq!(opts[1].key, "2");
        assert!(
            opts[1]
                .label
                .starts_with("Yes, and don't ask again for commands that start with"),
            "选项 2 label 截断后仍应保留开头: {:?}",
            opts[1].label
        );
        assert_eq!(opts[1].label.chars().count(), 60);
        assert_eq!(
            opts[2],
            MenuOption {
                key: "3".into(),
                label: "No, and tell Codex what to do differently (esc)".into()
            }
        );
    }

    // ── 2026-09-19 各 agent 待决策 UI 补锚(证据:codex 0.154.0 本机二进制
    //    字符串 / claude-code 2.1.278 官方包字符串 / kimi-code bundle 字符串
    //    / opencode master 源码;帧按各自已实测形态同构重建,非新捕获) ──

    const CODEX_PATCH_APPROVAL: &str = "…\n  Would you like to make the following edits?\n \n› 1. Yes, just this once\n  2. Yes, and don't ask again for these files\n  3. No, and tell Codex what to do differently\n \n  Press enter to confirm or esc to cancel";
    const CODEX_TRUST: &str = "…\nDo you trust the contents of this directory?\nWorking with untrusted contents comes with higher risk of prompt injection.\n\n  Yes, continue";
    const CLAUDE_PLAN_APPROVAL: &str = "…\nClaude has written up a plan and is ready to execute. Would you like to proceed?\n\n  ❯ 1. Yes, and bypass permissions\n    2. Yes, and manually approve edits\n    3. No, keep planning";
    const CLAUDE_ASK_QUESTION: &str = "…\nWhich approach do you prefer?\n\n  Option A\n  Option B\n\n↑/↓ to navigate · Enter to select · ←/→ to switch · Esc to cancel";
    const KIMI_TRUST: &str =
        "…\n Trust this folder?\n\n  ▶ 1. Trust this folder\n     2. Don't trust";
    const OPENCODE_QUESTION: &str = "…\n  ┃\n  ┃  Which framework?\n  ┃\n  ┃   1. React\n  ┃      主流选择\n  ┃   2. Vue\n  ┃\n  ┃  ↑↓ select  enter confirm  esc dismiss\n  ┃\n";
    const OPENCODE_ALWAYS_STAGE: &str = "…\n  ┃  △ Always allow\n  ┃  This will allow the following patterns until OpenCode is restarted\n  ┃  - npm test *\n  ┃\n  ┃  Confirm  Cancel\n  ┃\n";
    const OPENCODE_REJECT_STAGE: &str = "…\n  ┃  △ Reject permission\n  ┃  Tell OpenCode what to do differently\n  ┃\n  ┃  enter confirm  esc cancel\n  ┃\n";

    /// 逐 (agent, frame) 断言「首轮 poll 即检出 Waiting」的表驱动小工具。
    fn assert_waiting(w: &mut InteractionWatcher, agent: &str, frame: &str) {
        let evts = w.poll(&[obs("t1", Some(agent), frame)]);
        assert!(
            matches!(&evts[..], [InteractionEvent::Waiting { tab_id, agent_id, .. }]
                if tab_id == "t1" && agent_id == agent),
            "{agent} 的待决策帧必须检出 Waiting: {evts:?}"
        );
    }

    #[test]
    fn codex_approval_variants_wait() {
        let mut w = watcher();
        assert_waiting(&mut w, "codex", CODEX_PATCH_APPROVAL);
        let mut w = watcher();
        assert_waiting(&mut w, "codex", CODEX_TRUST);
        // 新版动态工具/MCP 审批屏(选项行锚点)
        let mut w = watcher();
        assert_waiting(
            &mut w,
            "codex",
            "…\n  Allow this request and continue.\n  Allow for this session\n  Always allow\n  Decline this request and continue.\n",
        );
        // 补丁审批的菜单选项可解析(与命令审批同构的 › N. 形态)
        let w = watcher();
        let opts = w.menu_options("codex", &framed(CODEX_PATCH_APPROVAL));
        assert_eq!(opts.len(), 3, "补丁审批菜单必须解析出 3 个选项: {opts:?}");
        assert_eq!(opts[0].label, "Yes, just this once");
    }

    #[test]
    fn claude_plan_and_question_wait() {
        let mut w = watcher();
        assert_waiting(&mut w, "claude-code", CLAUDE_PLAN_APPROVAL);
        let mut w = watcher();
        assert_waiting(&mut w, "claude-code", CLAUDE_ASK_QUESTION);
        // 计划审批数字选项可解析(❯ 选中符剥离)
        let w = watcher();
        let opts = w.menu_options("claude-code", &framed(CLAUDE_PLAN_APPROVAL));
        assert_eq!(opts.len(), 3, "计划审批菜单必须解析出 3 个选项: {opts:?}");
        assert_eq!(opts[0].label, "Yes, and bypass permissions");
    }

    #[test]
    fn kimi_trust_dialog_waits() {
        let mut w = watcher();
        assert_waiting(&mut w, "kimi-code", KIMI_TRUST);
    }

    #[test]
    fn opencode_question_and_permission_stages_wait() {
        let mut w = watcher();
        assert_waiting(&mut w, "opencode", OPENCODE_QUESTION);
        let mut w = watcher();
        assert_waiting(&mut w, "opencode", OPENCODE_ALWAYS_STAGE);
        let mut w = watcher();
        assert_waiting(&mut w, "opencode", OPENCODE_REJECT_STAGE);
        // 问答面板 footer 锚点在选项下方,menu_options 定位不到编号序列
        // → 解析为空,前端退化为聚焦/忽略(锁定该降级,防误以为能快捷回答)
        let w = watcher();
        assert!(w
            .menu_options("opencode", &framed(OPENCODE_QUESTION))
            .is_empty());
        // 既有锚点不被新锚点误伤:权限弹窗帧/空闲帧不命中新问答锚点
        assert!(w.matches("opencode", &framed(OPENCODE_APPROVAL_REAL)));
        assert!(!w.matches("opencode", &framed(OPENCODE_IDLE_REAL)));
    }

    #[test]
    fn idle_frames_do_not_hit_new_interaction_patterns() {
        // 新增锚点不得误伤各 agent 的空闲帧(误伤 = 永报 Waiting、
        // idle 再也报不出)。
        let w = watcher();
        assert!(!w.matches("kimi-code", &framed(KIMI_IDLE_REAL)));
        assert!(!w.matches("codex", &framed(CODEX_IDLE_REAL)));
        assert!(!w.matches("claude-code", &framed("…\n❯ \n⏵⏵ auto mode")));
        // kimi 问答面板锚点不误伤审批菜单空闲态之外的 busy 帧
        assert!(!w.matches("kimi-code", &framed(KIMI_BUSY_A)));
        // kimi 2.x 实测空闲帧(四种权限模式)同样不得命中交互锚点
        // (v2.3.5 review MINOR-5:2026-09-19 新增锚点只验证过 0.39 帧)
        for frame in [
            KIMI2_IDLE_MANUAL,
            KIMI2_IDLE_AUTO,
            KIMI2_IDLE_YOLO,
            KIMI2_IDLE_PLAN,
        ] {
            assert!(
                !w.matches("kimi-code", &framed(frame)),
                "kimi 2.x 空闲帧不得命中交互锚点"
            );
        }
    }

    #[test]
    fn idle_patterns_empty_agent_never_idles() {
        // 空 catalog:任何 agent 都不在 idle_matchers → 画面再像空闲帧也
        // 永不触发 Idle。锁「只配实测模式」约束:没配 idle_patterns 的
        // agent 不能因为形态相似被误报(2026-09-08 起 builtin agent 已
        // 全部配上,此测试改用空 catalog 不依赖具体 agent)。
        let (mut w, warnings) = InteractionWatcher::new(&Catalog::default());
        assert!(warnings.is_empty());
        w.poll(&[obs("t1", Some("some-cli"), KIMI_BUSY_A)]);
        for _ in 0..8 {
            assert!(w.poll(&[obs("t1", Some("some-cli"), KIMI_IDLE)]).is_empty());
        }
    }

    #[test]
    fn stability_entry_removed_when_tab_disappears_without_waiting() {
        // 从未进 Waiting 的 tab 也会积 stability 轨迹(busy→idle 检测);
        // tab 关闭后这条轨迹必须清掉,否则无界堆积(review 2026-08-17)。
        let mut w = watcher();
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE)]);
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE)]);
        assert!(!w.stability.is_empty(), "前置:stability 轨迹已积累");
        let evts = w.poll(&[]);
        assert!(evts.is_empty(), "从未 Waiting,不发 Resolved");
        assert!(w.stability.is_empty(), "tab 消失后 stability 条目必须清除");
    }

    #[test]
    fn waiting_resize_gen_removed_when_waiting_only_tab_disappears() {
        // v2.3.3 review R2-2:waiting_resize_gen 的插入面比 stability 宽
        // —— 纯 waiting 轮次的 tab(从未进 busy/idle 分支,没有 stability
        // 轨迹)也每轮被写入代际。旧实现借 stability 的 key 集清理,这种
        // tab 的条目永不移除,per-tab 死数据无界堆积;现按本 map 自己的
        // key 集清所有本轮未观察到的 tab。
        let mut w = watcher();
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_APPROVAL)]);
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_APPROVAL)]);
        assert!(
            !w.waiting_resize_gen.is_empty(),
            "前置:waiting 轮次已写入代际轨迹"
        );
        assert!(
            w.stability.is_empty(),
            "前置:纯 waiting 轮次从不进 busy/idle 分支,无 stability 轨迹"
        );
        let evts = w.poll(&[]);
        assert!(matches!(&evts[..], [InteractionEvent::Resolved { tab_id }] if tab_id == "t1"));
        assert!(
            w.waiting_resize_gen.is_empty(),
            "tab 消失后 waiting_resize_gen 条目必须清除(借 stability key 集会漏这种 tab)"
        );
    }

    // ---- 前台 agent 出现/退出迁移(2026-08-21)----

    #[test]
    fn first_observation_is_baseline_no_appeared() {
        // app 启动时已在跑的 agent:首轮观察只建基线,不发 Appeared
        // (存量感知走 coding_targets / waiting 回填,不靠事件刷屏)。
        let mut w = watcher();
        assert!(w
            .poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)])
            .is_empty());
    }

    #[test]
    fn agent_appears_after_baseline_emits_appeared_once() {
        let mut w = watcher();
        w.poll(&[obs("t1", None, KIMI_BUSY_A)]); // 基线:普通 shell 前台
        let evts = w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)]);
        assert!(
            matches!(&evts[..], [InteractionEvent::AgentAppeared { tab_id, agent_id }] if tab_id == "t1" && agent_id == "kimi-code"),
            "None→Some 迁移应发一次 AgentAppeared: {evts:?}"
        );
        // 持续在前台:不重复发
        assert!(w
            .poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)])
            .is_empty());
    }

    #[test]
    fn agent_exits_emits_exited_with_old_id() {
        let mut w = watcher();
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)]); // 基线
                                                              // 去抖(2026-08-21 review R1):第 1 轮 None 不发(ps 单轮失败不
                                                              // 误报退出),第 2 轮连续 None 才发 Exited
        assert!(
            w.poll(&[obs("t1", None, "$ ")]).is_empty(),
            "单轮 None 处于去抖期,不得发 Exited"
        );
        let evts = w.poll(&[obs("t1", None, "$ ")]); // 退出回 shell
        assert!(
            matches!(&evts[..], [InteractionEvent::AgentExited { tab_id, agent_id }] if tab_id == "t1" && agent_id == "kimi-code"),
            "连续两轮 None 应发 AgentExited 带原 agent_id: {evts:?}"
        );
        // 保持 shell 前台:不重复发
        assert!(w.poll(&[obs("t1", None, "$ ")]).is_empty());
    }

    #[test]
    fn agent_switch_emits_exited_old_only() {
        // 同 tab 前台 kimi → claude:只发 Exited(旧),不补 Appeared(新)
        // —— 退出/换人是绑定失效信号,必须立刻感知(切换 Some→Some 不走
        // 去抖,2026-08-21 review R1);新 agent 的存在由它后续的
        // waiting/idle 事件表达,一次切换不发两条噪音。
        let mut w = watcher();
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)]); // 基线
        let evts = w.poll(&[obs("t1", Some("claude-code"), KIMI_BUSY_A)]);
        assert!(
            matches!(&evts[..], [InteractionEvent::AgentExited { agent_id, .. }] if agent_id == "kimi-code"),
            "切换应只发 Exited(旧 agent): {evts:?}"
        );
        // 跟踪已更新到新 agent:claude 再退出时(连续两轮 None)Exited
        // 带 claude-code
        assert!(
            w.poll(&[obs("t1", None, "$ ")]).is_empty(),
            "第 1 轮 None 去抖中"
        );
        let evts = w.poll(&[obs("t1", None, "$ ")]);
        assert!(
            matches!(&evts[..], [InteractionEvent::AgentExited { agent_id, .. }] if agent_id == "claude-code"),
            "切换后跟踪必须指向新 agent: {evts:?}"
        );
    }

    #[test]
    fn tab_gone_does_not_emit_exited() {
        // tab 消失走 Resolved 清理路径,不重复发 Exited:chat 侧 pane 已
        // 移除,事件必被 tab-gone 闸丢弃,发了只是日志噪音。
        let mut w = watcher();
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)]); // 基线
        assert!(w.poll(&[]).is_empty(), "tab 消失不发 AgentExited");
        // tab 重建后首轮仍是基线(跟踪已随清理移除),不补发 Appeared
        assert!(w
            .poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)])
            .is_empty());
    }

    #[test]
    fn foreground_identification_loss_reads_as_exited_then_recovers() {
        // 已知识别盲区(2026-08-21):Ctrl-Z 挂起 / tmux 内运行都会让
        // tcgetpgrp/ps 白名单识别翻 None —— 持续两轮(去抖阈值)后同样
        // 表现为 Exited。这是有意的保守语义:宁可误报退出,也不让 chat
        // 把过期绑定继续当事实喂 LLM;agent 回到前台时 Appeared 修正。
        let mut w = watcher();
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)]); // 基线
                                                              // 去抖(2026-08-21 review R1):单轮识别丢失不发(ps 瞬时失败全 tab
                                                              // 翻 None 的场景),连续两轮才当「真退出」
        assert!(
            w.poll(&[obs("t1", None, KIMI_BUSY_A)]).is_empty(),
            "单轮 Ctrl-Z/识别丢失处于去抖期,不得发 Exited"
        );
        let evts = w.poll(&[obs("t1", None, KIMI_BUSY_A)]); // 模拟 Ctrl-Z
        assert!(
            matches!(&evts[..], [InteractionEvent::AgentExited { agent_id, .. }] if agent_id == "kimi-code"),
            "连续两轮识别丢失应保守地发 Exited: {evts:?}"
        );
        let evts = w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)]); // fg 回来
        assert!(
            matches!(&evts[..], [InteractionEvent::AgentAppeared { agent_id, .. }] if agent_id == "kimi-code"),
            "识别恢复应发 Appeared 修正: {evts:?}"
        );
    }

    #[test]
    fn foreground_single_round_loss_is_debounced_and_recovery_clears_count() {
        // 去抖恢复(2026-08-21 review R1):单轮 None 后第 2 轮变回 Some
        // —— 不发 Exited(去抖生效)、不发 Appeared(跟踪从未变过,恢复
        // 是平凡路径);且去抖计数清零:之后再 None 需重新累计满两轮
        // 才发 Exited(否则恢复前的那 1 轮会被继承,下次首轮就误发)。
        let mut w = watcher();
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)]); // 基线
                                                              // 单轮 None:去抖,不发
        assert!(w.poll(&[obs("t1", None, KIMI_BUSY_A)]).is_empty());
        // 第 2 轮恢复为同一 agent:不发任何事件(Exited 未到阈值、
        // Appeared 不需要——跟踪一直是 kimi-code)
        assert!(w
            .poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)])
            .is_empty());
        // 计数已清零:重新 None 第 1 轮仍不发
        assert!(
            w.poll(&[obs("t1", None, KIMI_BUSY_A)]).is_empty(),
            "恢复后计数清零,第 1 轮 None 不得继承旧计数直接发"
        );
        // 第 2 轮 None 才发
        let evts = w.poll(&[obs("t1", None, KIMI_BUSY_A)]);
        assert!(
            matches!(&evts[..], [InteractionEvent::AgentExited { agent_id, .. }] if agent_id == "kimi-code"),
            "恢复后重新累计满两轮 None 应发 Exited: {evts:?}"
        );
    }

    // ─── 2026-10-01:识别不确定(fg_unknown)轮次 ────────────────────────
    // 陈旧 fg pgid / 断链 / ps 空洞不是「agent 退出」的证据。实测 kimi
    // 2.1.1 启动期 20s 周期的识别空洞 90s 内抖出 5 次 Exited/Appeared,
    // 侧栏卡片闪没、实例号 #1→#5 虚增。Unknown 轮整轮跳过。

    #[test]
    fn unknown_rounds_do_not_flap_fg_state() {
        let mut w = watcher();
        w.poll(&[obs("t1", None, "$ ")]); // 基线(zsh)
        let evts = drop_status(w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)]));
        assert!(
            matches!(&evts[..], [InteractionEvent::AgentAppeared { .. }]),
            "出现一次: {evts:?}"
        );
        // 识别空洞连来 5 轮:零事件 —— 旧版 2 轮就误发 Exited。
        for i in 0..5 {
            let evts = w.poll(&[obs_unknown("t1")]);
            assert!(
                evts.is_empty(),
                "unknown 第 {} 轮不得发任何事件: {evts:?}",
                i + 1
            );
        }
        // 检测恢复为同一 agent:零事件(跟踪从未变,不补 Appeared)——
        // 旧版在此复活卡片、实例号 +1。
        let evts = drop_status(w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)]));
        assert!(evts.is_empty(), "恢复同 agent 不得补发: {evts:?}");
    }

    #[test]
    fn unknown_rounds_preserve_exit_debounce_for_confirmed_none() {
        // unknown 不计去抖,但确认 None(zsh 前台)照旧累计 —— 真实退出
        // 语义不变:unknown 穿插期间确认 None 满两轮仍发 Exited。
        let mut w = watcher();
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)]); // 基线
        assert!(w.poll(&[obs_unknown("t1")]).is_empty());
        assert!(
            w.poll(&[obs("t1", None, "$ ")]).is_empty(),
            "确认 None 第 1 轮:去抖中"
        );
        assert!(w.poll(&[obs_unknown("t1")]).is_empty());
        let evts = w.poll(&[obs("t1", None, "$ ")]);
        assert!(
            matches!(&evts[..], [InteractionEvent::AgentExited { agent_id, .. }] if agent_id == "kimi-code"),
            "确认 None 累计满两轮(中间隔着 unknown)仍应退出: {evts:?}"
        );
    }

    #[test]
    fn unknown_round_skips_idle_and_status_evaluation() {
        // unknown 轮不评估 busy/idle/状态栏:稳定性轨迹原样保留,空洞
        // 期间不报 Idle、不把 idle_armed 等状态清零(旧版 None 轮会清
        // stability,空洞结束后 idle 判定从头再来 —— 闪断期丢 idle)。
        let mut w = watcher();
        let idle_tail = "…\n│ > │\n";
        // 走到 armed(画面变过)且静止计数已有进度但未到阈值:
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)]); // 基线(动)
        w.poll(&[obs("t1", Some("kimi-code"), idle_tail)]); // 画面变 → armed
        for _ in 0..IDLE_THRESHOLD - 1 {
            w.poll(&[obs("t1", Some("kimi-code"), idle_tail)]); // 静止累计
        }
        // 穿插 unknown:不积累、不清零、不发
        assert!(w.poll(&[obs_unknown("t1")]).is_empty());
        // 空洞结束后继续累计到阈值:Idle 照常发(轨迹没被清)
        let evts = drop_status(w.poll(&[obs("t1", Some("kimi-code"), idle_tail)]));
        assert!(
            matches!(&evts[..], [InteractionEvent::Idle { agent_id, .. }] if agent_id == "kimi-code"),
            "unknown 不清稳定性轨迹,空洞后一轮补满阈值即发 Idle: {evts:?}"
        );
    }

    #[test]
    fn unknown_does_not_consume_baseline_round() {
        // 首轮观察即 unknown:不建基线;随后首个有效观察仍按基线语义 ——
        let mut w = watcher();
        assert!(w.poll(&[obs_unknown("t1")]).is_empty());
        let evts = drop_status(w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)]));
        assert!(
            evts.is_empty(),
            "unknown 后首轮有效观察只建基线,不发 Appeared: {evts:?}"
        );
    }

    #[test]
    fn foreground_switch_during_debounce_emits_exited_immediately() {
        // 去抖期内的切换(2026-08-21 review R1):单轮 None 后第 2 轮直接
        // 变成另一个 agent(Some→Some)——切换是明确的「绑定失效」信号,
        // 不走去抖,立即发 Exited(旧 agent)。
        let mut w = watcher();
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_BUSY_A)]); // 基线
        assert!(w.poll(&[obs("t1", None, KIMI_BUSY_A)]).is_empty()); // 第 1 轮 None:去抖中
        let evts = w.poll(&[obs("t1", Some("claude-code"), KIMI_BUSY_A)]); // 第 2 轮:换 agent
        assert!(
            matches!(&evts[..], [InteractionEvent::AgentExited { agent_id, .. }] if agent_id == "kimi-code"),
            "去抖期内的 Some→Some 切换必须立即发 Exited(旧 agent): {evts:?}"
        );
    }

    // ---- 交叉误撞补全(2026-08-21 review R3)----
    // 既有 cli_patterns_do_not_cross_fire / opencode_approval_and_idle… 只锁
    // 了部分 agent 对;本轮补齐审批帧 ↔ busy(spinner)帧的互不误报矩阵。

    #[test]
    fn approval_vs_busy_frames_no_cross_fire() {
        // 交叉误撞补全(review R3):opencode 审批帧配其它 agent —— waiting
        // 锚互不命中;busy(spinner)帧配 opencode 不触发 waiting、也不触发
        // idle(spinner 帧里既无审批锚也无 idle 锚)。
        let mut w = watcher();
        // opencode 审批帧配 kimi-code / claude-code:不 Waiting、静止不 Idle
        // (各 agent 用独立 tab_id,避免 fg 切换 Exited 误扰)
        for (i, agent) in ["kimi-code", "claude-code"].iter().enumerate() {
            let tab = format!("t{i}");
            assert!(
                w.poll(&[obs(&tab, Some(agent), OPENCODE_APPROVAL_REAL)])
                    .is_empty(),
                "opencode 审批帧不得误报 {agent} Waiting"
            );
            for _ in 0..6 {
                assert!(
                    w.poll(&[obs(&tab, Some(agent), OPENCODE_APPROVAL_REAL)])
                        .is_empty(),
                    "opencode 审批帧静止多轮不得误报 {agent} Idle"
                );
            }
        }
        // busy spinner 帧配 opencode:审批锚与 idle 锚均不命中
        // (tab 用 t2,避开上面 t0/t1 的 fg 跟踪)
        assert!(w
            .poll(&[obs("t2", Some("opencode"), KIMI_BUSY_A)])
            .is_empty());
        assert!(w
            .poll(&[obs("t2", Some("opencode"), KIMI_BUSY_B)])
            .is_empty());
    }

    #[test]
    fn codex_frames_no_cross_fire() {
        // codex 帧交叉核对(2026-09-08 实测帧):
        // 方向 1 —— codex 审批帧配 kimi/opencode:各自的 waiting 锚不命中
        // (codex 的 `›` U+203A ≠ kimi 的 ▶ U+25B6,prompt/footer 文案也互
        // 不相同),静止多轮也不触 Idle(弹窗顶替输入行,各家 idle 锚都不
        // 在屏上)。
        let mut w = watcher();
        for (i, agent) in ["kimi-code", "opencode"].iter().enumerate() {
            let tab = format!("t{i}");
            assert!(
                w.poll(&[obs(&tab, Some(agent), CODEX_APPROVAL_REAL)])
                    .is_empty(),
                "codex 审批帧不得误报 {agent} Waiting"
            );
            for _ in 0..6 {
                assert!(
                    w.poll(&[obs(&tab, Some(agent), CODEX_APPROVAL_REAL)])
                        .is_empty(),
                    "codex 审批帧静止多轮不得误报 {agent} Idle"
                );
            }
        }
        // 方向 2 —— codex 空闲帧配其它 agent:waiting/idle 锚均不命中
        // (codex 占位输入行是 `› Ask Codex to do anything`,各家 idle 锚
        // 都不认 `›`)。tab 用 t3..t5,避开上面的 fg 跟踪。
        for (i, agent) in ["claude-code", "kimi-code", "opencode"].iter().enumerate() {
            let tab = format!("t{}", i + 3);
            assert!(w
                .poll(&[obs(&tab, Some(agent), CODEX_IDLE_REAL)])
                .is_empty());
            for _ in 0..6 {
                assert!(
                    w.poll(&[obs(&tab, Some(agent), CODEX_IDLE_REAL)])
                        .is_empty(),
                    "codex 空闲帧静止多轮不得误报 {agent} Idle"
                );
            }
        }
        // 方向 3 —— 其它 agent 的实测帧配 codex:codex 的 waiting/idle 锚
        // 均不命中(`Ask Codex to do anything` 只出现在 codex 画面)。
        let mut w2 = watcher();
        for frame in [
            KIMI_APPROVAL,
            KIMI_IDLE_REAL,
            CLAUDE_IDLE_REAL,
            OPENCODE_APPROVAL_REAL,
            OPENCODE_IDLE_REAL,
        ] {
            for _ in 0..6 {
                assert!(
                    w2.poll(&[obs("tc", Some("codex"), frame)]).is_empty(),
                    "其它 agent 帧不得误报 codex 事件"
                );
            }
        }
        // 已知共用语(记录在案,非误报):claude-code 的 interaction 锚
        // `Yes, and don't ask again` 会命中 codex 审批帧的选项 2 文案 ——
        // 运行时无碍(waiting/idle 判定都按前台进程识别出的 agent_id 隔离,
        // codex tab 永远不会拿 claude 的模式去匹配)。此处钉死该事实;
        // 若未来 claude 的模式收窄,本断言需一并重估。
        let mut w3 = watcher();
        let evts = w3.poll(&[obs("tx", Some("claude-code"), CODEX_APPROVAL_REAL)]);
        assert!(
            matches!(&evts[..], [InteractionEvent::Waiting { .. }]),
            "记录已知共用语:claude 锚命中 codex 审批帧选项 2: {evts:?}"
        );
        // kimi idle 锚 `│\s*>\s*│` 与 codex 首屏标题行 `│ >_ OpenAI Codex`
        // 的近似误撞检查:`>` 后紧跟 `_` 不是空白,不得命中。
        let w4 = watcher();
        assert!(
            !w4.idle_matches(
                "kimi-code",
                &framed("│ >_ OpenAI Codex (v0.153.4)                │")
            ),
            "kimi idle 锚不得命中 codex 标题行"
        );
    }

    /// 2026-09-11:reasonix 数字菜单用例随该 agent 移除后,`❯` 前缀分支
    /// 失去覆盖(分支本身保留 —— 与 claude-code 输入行同形,防某些 TUI
    /// 菜单用该符号)。这里用纯函数锁全部已实测前缀 + 非菜单行拒绝。
    #[test]
    fn parse_option_line_strips_known_prefixes() {
        assert_eq!(
            parse_option_line("   ▶ 1. Approve once"),
            Some((1, "Approve once".into()))
        );
        assert_eq!(
            parse_option_line(" ❯ 2. 本次允许"),
            Some((2, "本次允许".into()))
        );
        assert_eq!(parse_option_line("› 3. No"), Some((3, "No".into())));
        assert_eq!(parse_option_line("4) 拒绝"), Some((4, "拒绝".into())));
        // 非菜单行:无编号 / 两位数编号(写回键只支持个位,收了也答不了)。
        assert_eq!(parse_option_line("   no digits"), None);
        assert_eq!(parse_option_line("10. two digits"), None);
    }

    // ── Task 5(2026-11-23 spec §8.3):有界 pattern health ──────────────
    // 只记结构元数据(命中 / 连续失配 / 尺寸 / 固定短码),零屏幕正文;
    // 失配只表示「可能漂移」,绝不推导「版本不支持」。

    /// 静止、有前台 Agent、无输入框 / 无对话框 / 无 busy,但底部状态栏
    /// 可解析 —— 旧聚合闸里「status 命中」不得掩盖 idle 失配。
    const HEALTH_STATUS_ONLY: &str =
        "…\n work log line\n K3 thinking: high  …/proj\n context: 0% (0/1M)\n";
    /// 完全没有可解析结构的静止画面。
    const HEALTH_UNRECOGNIZED: &str = "…\n unrecognized static prompt line\n";
    /// 带秘密的同一形态(零正文日志测试用)。
    const HEALTH_SECRET: &str =
        "…\n unrecognized static prompt line\n SECRETVALUE 4111 1111 1111 1111\n";
    /// **漂移后的**审批菜单:问题行 + 合法编号选项,但不命中 kimi 的
    /// interaction_patterns —— 结构化证据必须独立发现它。
    const HEALTH_DRIFTED_APPROVAL: &str =
        "…\n ▶ Proceed with this change?\n\n   1. Allow once\n   2. Allow always\n   3. Deny\n";
    /// 输入锚点在屏、idle 正则命中的静止画面;光标由用例显式放到锚点行
    /// **之外**(真实桌面矩阵尚未实测的真实光标形态)。带秘密正文,
    /// 用来验证新增诊断零正文。
    const HEALTH_SECRET_IDLE: &str =
        "…\n SECRETVALUE 4111 1111 1111 1111\n ╭──────────╮\n │ >        │\n ╰──────────╯\n  deepseek-v4-flash thinking\n";
    /// assistant 行文里的编号计划 + 问句 + **可见输入框**:不是对话框。
    const HEALTH_PROSE_PLAN: &str =
        "…\n Here is the plan:\n 1. Add parser\n 2. Add tests\n Shall I proceed?\n ╭──────────╮\n │ >        │\n ╰──────────╯\n";

    fn health_state(
        w: &InteractionWatcher,
        tab: &str,
        category: PatternCategory,
    ) -> PatternHealthState {
        health_entry(w, tab, category).state
    }

    fn health_entry(
        w: &InteractionWatcher,
        tab: &str,
        category: PatternCategory,
    ) -> PatternHealthSnapshot {
        w.pattern_health(tab)
            .into_iter()
            .find(|entry| entry.category == category)
            .expect("pattern health 必须固定给出四类")
    }

    #[test]
    fn pattern_health_waiting_then_idle_never_marks_waiting_drift() {
        let mut w = watcher();
        // 审批对话框(结构活动 + waiting 命中)持续静止。
        for _ in 0..5 {
            w.poll(&[obs("t1", Some("kimi-code"), KIMI_APPROVAL)]);
        }
        assert_eq!(
            health_state(&w, "t1", PatternCategory::Waiting),
            PatternHealthState::Healthy,
            "活动对话框命中 → Waiting 健康"
        );
        // 用户作答后画面回到空闲输入框:waiting 不再命中是**正常**语义,
        // 不得因此把 Waiting 记成漂移;idle 命中解释这张静止画面。
        for _ in 0..PATTERN_HEALTH_MISS_ROUNDS * 2 {
            w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE)]);
        }
        let waiting = health_state(&w, "t1", PatternCategory::Waiting);
        assert!(
            !matches!(
                waiting,
                PatternHealthState::SuspectedDrift | PatternHealthState::Degraded
            ),
            "waiting→idle 的正常迁移不得给 Waiting 记漂移: {waiting:?}"
        );
        assert_eq!(
            health_state(&w, "t1", PatternCategory::Idle),
            PatternHealthState::Healthy
        );
        assert!(
            w.take_pattern_health_reports().is_empty(),
            "正常 waiting→idle 不得产生任何失配上报"
        );
    }

    #[test]
    fn pattern_health_normal_busy_spinner_never_drifts() {
        let mut w = watcher();
        // 每轮画面都在变(spinner / 流式输出)= 正常 busy:任何类别都
        // 不得累计失配(静止闸的既有不变量)。
        for i in 0..PATTERN_HEALTH_MISS_ROUNDS * 2 {
            w.poll(&[obs("t1", Some("kimi-code"), &format!("frame {i}"))]);
        }
        assert!(w.take_pattern_health_reports().is_empty());
        for category in PatternCategory::ALL {
            assert_ne!(
                health_state(&w, "t1", category),
                PatternHealthState::SuspectedDrift
            );
        }
    }

    /// review I1:状态栏解析成功不得掩盖 idle 正则失配(旧 tracker 只认
    /// waiting||idle 命中;status / busy 不是解释项)。
    #[test]
    fn pattern_health_status_bar_cannot_mask_idle_miss() {
        let mut w = watcher();
        for _ in 0..PATTERN_HEALTH_MISS_ROUNDS {
            w.poll(&[obs("t1", Some("kimi-code"), HEALTH_STATUS_ONLY)]);
        }
        let reports = w.take_pattern_health_reports();
        assert_eq!(reports.len(), 1, "只有 Idle 一类需要上报: {reports:?}");
        assert_eq!(reports[0].category, PatternCategory::Idle);
        assert_eq!(
            reports[0].reason_code,
            PatternHealthReason::StaticUnattributed
        );
        assert_eq!(
            health_state(&w, "t1", PatternCategory::Status),
            PatternHealthState::Healthy,
            "状态栏本身解析成功 → Status 健康"
        );
        assert_eq!(
            health_state(&w, "t1", PatternCategory::Idle),
            PatternHealthState::SuspectedDrift
        );
    }

    /// 2026-11-26 review(阻塞项 2):idle 正则命中但输入区**未证明为空**
    /// (光标不在输入锚点行 ⇒ Unknown)时,Idle 类不得继续记 Healthy。
    /// 四家 fixture 会合成光标位置,真实桌面矩阵的光标形态仍是
    /// `not_measured` —— 若真实光标不在锚点行,Idle 会永久静默而旧健康表
    /// 仍报「正常」。这里锁定:idle 不发出、健康不记 Healthy、有界 streak
    /// 与固定原因短码、零屏幕正文。
    #[test]
    fn pattern_health_unverified_idle_input_is_never_healthy() {
        let mut w = watcher();
        let observed = TabObservation::from_frame(
            "t1".into(),
            Some("kimi-code".into()),
            crate::pty::screen_frame::ScreenFrame::for_test_with_cursor(
                HEALTH_SECRET_IDLE,
                0,
                0,
                4,
            ),
            Some("1:1".into()),
            None,
        );
        let events = w.poll(std::slice::from_ref(&observed));
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, InteractionEvent::Idle { .. })),
            "输入区未证明为空时不得发 Idle: {events:?}"
        );
        // 固定短码从第一轮静止起就可观察(尚不宣称漂移,state 不是 Healthy)。
        let first = health_entry(&w, "t1", PatternCategory::Idle);
        assert_eq!(
            first.reason_code,
            Some(PatternHealthReason::IdleInputUnconfirmed)
        );
        assert_eq!(first.consecutive_misses, 1);
        assert_ne!(first.state, PatternHealthState::Healthy);
        for round in 1..PATTERN_HEALTH_MISS_ROUNDS {
            let events = w.poll(std::slice::from_ref(&observed));
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, InteractionEvent::Idle { .. })),
                "输入区未证明为空时不得发 Idle(第 {round} 轮): {events:?}"
            );
        }
        assert_eq!(
            w.screen_activity("t1").input_state,
            InputState::Unknown,
            "前置:光标不在输入锚点行 ⇒ 输入区 Unknown"
        );
        let reports = w.take_pattern_health_reports();
        assert_eq!(reports.len(), 1, "只有 Idle 一类需要上报: {reports:?}");
        assert_eq!(reports[0].category, PatternCategory::Idle);
        assert_eq!(
            reports[0].reason_code,
            PatternHealthReason::IdleInputUnconfirmed,
            "未证明为空的原因必须与普通零命中和可见草稿区分"
        );
        let idle = health_entry(&w, "t1", PatternCategory::Idle);
        assert_ne!(
            idle.state,
            PatternHealthState::Healthy,
            "未证明为空的 idle 命中不得记健康: {idle:?}"
        );
        assert_eq!(idle.consecutive_misses, PATTERN_HEALTH_MISS_ROUNDS);
        // 零正文:快照(含固定原因短码)不得携带画面内容。
        let wire = serde_json::to_string(&w.pattern_health("t1")).unwrap();
        assert!(!wire.contains("SECRETVALUE"), "健康快照不得含屏幕正文");
        assert!(!wire.contains("4416"), "健康快照不得含屏幕正文");
        // 继续静止只升到 Degraded;计数有界,不重复上报。
        for _ in 0..PATTERN_HEALTH_MISS_ROUNDS {
            w.poll(std::slice::from_ref(&observed));
        }
        assert!(w.take_pattern_health_reports().is_empty());
        let degraded = health_entry(&w, "t1", PatternCategory::Idle);
        assert_eq!(degraded.state, PatternHealthState::Degraded);
        assert_eq!(
            degraded.consecutive_misses,
            PATTERN_HEALTH_MISS_ROUNDS * 2,
            "streak 必须按轮数有界增长"
        );
    }

    /// 同一形态的**可见草稿**分支:锚点命中、输入框有用户正文
    /// (`NonEmpty`)同样不得记 Healthy;原因短码与 Unknown 分支区分,
    /// 便于诊断「只是草稿」还是「光标形态不符」。
    #[test]
    fn pattern_health_visible_idle_draft_is_never_healthy() {
        let mut w = watcher();
        let typed = "…\n╹▀ typed draft";
        for round in 0..PATTERN_HEALTH_MISS_ROUNDS {
            let events = w.poll(&[obs_cursor("t1", Some("opencode"), typed, 1)]);
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, InteractionEvent::Idle { .. })),
                "输入框可见正文时不得发 Idle(第 {round} 轮): {events:?}"
            );
        }
        assert_eq!(w.screen_activity("t1").input_state, InputState::NonEmpty);
        assert!(
            w.take_pattern_health_reports().is_empty(),
            "可见草稿不是正则漂移,不得累计后上报"
        );
        let idle = health_entry(&w, "t1", PatternCategory::Idle);
        assert_eq!(idle.state, PatternHealthState::Unknown, "{idle:?}");
        assert_eq!(idle.consecutive_misses, 0, "{idle:?}");
        assert_eq!(
            idle.reason_code,
            Some(PatternHealthReason::IdleInputNotEmpty)
        );
    }

    /// 未证明为空的 idle 只在**静止**轮累计失配:真实流式输出(每轮换帧)
    /// 既不得被记成漂移,也不得借用旧命中冒充 Healthy —— 保持 Unknown。
    #[test]
    fn pattern_health_unverified_idle_on_changing_frames_never_drifts() {
        let mut w = watcher();
        for i in 0..PATTERN_HEALTH_MISS_ROUNDS * 2 {
            let body =
                format!("…\n stream line {i}\n ╭──────────╮\n │ >        │\n ╰──────────╯\n");
            let observed = TabObservation::from_frame(
                "t1".into(),
                Some("kimi-code".into()),
                crate::pty::screen_frame::ScreenFrame::for_test_with_cursor(&body, 0, 0, 4),
                Some("1:1".into()),
                None,
            );
            w.poll(std::slice::from_ref(&observed));
        }
        assert!(
            w.take_pattern_health_reports().is_empty(),
            "画面持续变化不得累计未证明空闲的失配"
        );
        assert_eq!(
            health_state(&w, "t1", PatternCategory::Idle),
            PatternHealthState::Unknown,
            "既无证明命中也无连续失配 ⇒ Unknown(不是 Healthy)"
        );
    }

    /// review I1 反向:idle 命中不得被当成状态栏健康的证据;状态栏缺席
    /// 也不得被记成 Status 漂移。
    #[test]
    fn pattern_health_idle_hit_does_not_imply_status_health() {
        let mut w = watcher();
        for _ in 0..PATTERN_HEALTH_MISS_ROUNDS * 2 {
            w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE)]);
        }
        assert!(w.take_pattern_health_reports().is_empty());
        assert_eq!(
            health_state(&w, "t1", PatternCategory::Idle),
            PatternHealthState::Healthy
        );
        assert_eq!(
            health_state(&w, "t1", PatternCategory::Status),
            PatternHealthState::Unknown,
            "KIMI_IDLE 没有状态行区域 → Status 保持无证据(不是 Healthy,更不是漂移)"
        );
    }

    /// review I2:结构对话框(问题行 + 合法编号选项)在屏,但 waiting
    /// 正则不识别它 —— 结构化证据必须让 Waiting 真正可被怀疑。
    #[test]
    fn pattern_health_structural_dialog_without_pattern_is_waiting_drift() {
        let mut w = watcher();
        for _ in 0..PATTERN_HEALTH_MISS_ROUNDS {
            w.poll(&[obs("t1", Some("kimi-code"), HEALTH_DRIFTED_APPROVAL)]);
        }
        let reports = w.take_pattern_health_reports();
        assert_eq!(reports.len(), 1, "结构对话框失配只记 Waiting: {reports:?}");
        assert_eq!(reports[0].category, PatternCategory::Waiting);
        assert_eq!(
            reports[0].reason_code,
            PatternHealthReason::DialogWithoutPattern
        );
        assert_eq!(
            health_state(&w, "t1", PatternCategory::Waiting),
            PatternHealthState::SuspectedDrift
        );
        assert_eq!(
            health_state(&w, "t1", PatternCategory::Idle),
            PatternHealthState::Unknown,
            "对话框在屏时空闲缺席是正常语义,不得记 Idle 漂移"
        );
    }

    /// review I2 反向:命中 waiting 正则的真实对话框保持 Healthy。
    #[test]
    fn pattern_health_matched_dialog_is_healthy_and_never_drifts() {
        let mut w = watcher();
        for _ in 0..PATTERN_HEALTH_MISS_ROUNDS * 2 {
            w.poll(&[obs("t1", Some("kimi-code"), KIMI_APPROVAL)]);
        }
        assert!(w.take_pattern_health_reports().is_empty());
        assert_eq!(
            health_state(&w, "t1", PatternCategory::Waiting),
            PatternHealthState::Healthy
        );
    }

    /// 纯结构判定的边界(不依赖 catalog 正则):只有「问题行 + 从 1 开始
    /// 的连续编号选项块」成立;非编号选择器 / 无问号 / 断号 / 单选项 /
    /// 窗口外一律 false(这些情况保持 Unknown,记录为识别限制)。
    #[test]
    fn structural_dialog_window_requires_question_and_numbered_options() {
        fn lines(text: &str) -> Vec<&str> {
            text.lines().collect()
        }
        assert!(structural_dialog_window(
            &lines("Proceed?\n1. Yes\n2. No\n"),
            3
        ));
        // kimi 形态:问题行 + 命令预览 + 空行 + 选项。
        assert!(structural_dialog_window(
            &lines("Run this command?\n\n$ ls\n\n1. Approve once\n2. Reject\n"),
            6
        ));
        // 没有问号 / 编号不从 1 开始 / 断号 / 单条选项 → 不是对话框。
        assert!(!structural_dialog_window(
            &lines("Choose one\n1. Yes\n2. No\n"),
            3
        ));
        assert!(!structural_dialog_window(
            &lines("Proceed?\n2. Yes\n3. No\n"),
            3
        ));
        assert!(!structural_dialog_window(
            &lines("Proceed?\n1. Yes\n3. No\n"),
            3
        ));
        assert!(!structural_dialog_window(&lines("Proceed?\n1. Yes\n"), 2));
        // 非编号单行选择器(opencode ⇆ 形态)无法可靠识别 → 保持 Unknown。
        assert!(!structural_dialog_window(
            &lines("Permission required?\nAllow once   Allow always   Reject\n"),
            2
        ));
        // 选项块在窗口之外(band_end 之上)不参与判定。
        assert!(!structural_dialog_window(
            &lines("Proceed?\n1. Yes\n2. No\n"),
            1
        ));
    }

    /// review I2 负例:assistant 行文里的编号计划 + 问句,只要输入框
    /// 还在屏上就不是活动对话框(不得制造 Waiting 漂移)。
    #[test]
    fn pattern_health_prose_numbered_plan_is_not_a_dialog() {
        let mut w = watcher();
        for _ in 0..PATTERN_HEALTH_MISS_ROUNDS * 2 {
            w.poll(&[obs("t1", Some("kimi-code"), HEALTH_PROSE_PLAN)]);
        }
        assert!(w.take_pattern_health_reports().is_empty());
        assert!(
            !matches!(
                health_state(&w, "t1", PatternCategory::Waiting),
                PatternHealthState::SuspectedDrift | PatternHealthState::Degraded
            ),
            "行文计划不是对话框"
        );
        assert_eq!(
            health_state(&w, "t1", PatternCategory::Idle),
            PatternHealthState::Healthy
        );
    }

    #[test]
    fn pattern_health_static_unattributed_idle_only_reports_once_then_escalates() {
        let mut w = watcher();
        // 首轮是基线,之后每轮计数:第 PATTERN_HEALTH_MISS_ROUNDS 轮达阈值。
        for _ in 0..PATTERN_HEALTH_MISS_ROUNDS {
            w.poll(&[obs("t1", Some("kimi-code"), HEALTH_UNRECOGNIZED)]);
        }
        let reports = w.take_pattern_health_reports();
        assert_eq!(
            reports.len(),
            1,
            "无法归因的静止零命中只记 Idle: {reports:?}"
        );
        let report = &reports[0];
        assert_eq!(report.tab_id, "t1");
        assert_eq!(report.agent_id, "kimi-code");
        assert_eq!(report.category, PatternCategory::Idle);
        assert_eq!(report.misses, PATTERN_HEALTH_MISS_ROUNDS);
        assert_eq!(report.reason_code, PatternHealthReason::StaticUnattributed);
        assert!(report.rows > 0 && report.cols > 0);
        assert_eq!(
            health_state(&w, "t1", PatternCategory::Idle),
            PatternHealthState::SuspectedDrift
        );
        assert_eq!(
            health_state(&w, "t1", PatternCategory::Waiting),
            PatternHealthState::Unknown,
            "没有结构对话框证据时 Waiting 保持 Unknown,不借用聚合失配"
        );
        // streak 只报一次;继续静止一个窗口才升为 degraded。
        for _ in 0..PATTERN_HEALTH_MISS_ROUNDS {
            w.poll(&[obs("t1", Some("kimi-code"), HEALTH_UNRECOGNIZED)]);
        }
        assert!(w.take_pattern_health_reports().is_empty());
        assert_eq!(
            health_state(&w, "t1", PatternCategory::Idle),
            PatternHealthState::Degraded
        );
        // 命中恢复:Healthy 并清零。
        w.poll(&[obs("t1", Some("kimi-code"), KIMI_IDLE)]);
        let idle = health_entry(&w, "t1", PatternCategory::Idle);
        assert_eq!(idle.state, PatternHealthState::Healthy);
        assert_eq!(idle.consecutive_misses, 0);
        assert!(idle.last_match_ms.is_some());
    }

    /// review M1:miss 清零时陈旧 reason_code 必须一起清掉(不能残留
    /// 上一段 streak 的解释)。
    #[test]
    fn pattern_health_frame_change_resets_streak_and_reason() {
        let mut w = watcher();
        for _ in 0..PATTERN_HEALTH_MISS_ROUNDS {
            w.poll(&[obs("t1", Some("kimi-code"), HEALTH_UNRECOGNIZED)]);
        }
        assert_eq!(w.take_pattern_health_reports().len(), 1);
        assert!(health_entry(&w, "t1", PatternCategory::Idle)
            .reason_code
            .is_some());
        // 画面变一次:streak 清零 + reason 清空,不达阈值、不上报。
        w.poll(&[obs(
            "t1",
            Some("kimi-code"),
            "…\n another unrecognized line\n",
        )]);
        assert!(w.take_pattern_health_reports().is_empty());
        let idle = health_entry(&w, "t1", PatternCategory::Idle);
        assert_eq!(idle.consecutive_misses, 0);
        assert!(
            idle.reason_code.is_none(),
            "清零必须同时清掉陈旧 reason_code"
        );
        // 新画面重新静止满阈值才报。
        for _ in 0..PATTERN_HEALTH_MISS_ROUNDS {
            w.poll(&[obs(
                "t1",
                Some("kimi-code"),
                "…\n another unrecognized line\n",
            )]);
        }
        assert_eq!(
            health_state(&w, "t1", PatternCategory::Idle),
            PatternHealthState::SuspectedDrift
        );
    }

    /// review I3:未判定轮(无前台识别 / 空帧)既不计也不清已有 streak。
    #[test]
    fn pattern_health_unjudgeable_round_preserves_streak() {
        let mut w = watcher();
        for _ in 0..PATTERN_HEALTH_MISS_ROUNDS - 1 {
            w.poll(&[obs("t1", Some("kimi-code"), HEALTH_UNRECOGNIZED)]);
        }
        let before = health_entry(&w, "t1", PatternCategory::Idle);
        assert_eq!(before.consecutive_misses, PATTERN_HEALTH_MISS_ROUNDS - 1);
        // 单轮 ps 失败(无前台识别):不可判定,不计数也不清。
        w.poll(&[obs("t1", None, HEALTH_UNRECOGNIZED)]);
        assert!(w.take_pattern_health_reports().is_empty());
        // 单轮空帧:同样不可判定。
        w.poll(&[obs("t1", Some("kimi-code"), "")]);
        assert!(w.take_pattern_health_reports().is_empty());
        let after = health_entry(&w, "t1", PatternCategory::Idle);
        assert_eq!(
            after.consecutive_misses,
            PATTERN_HEALTH_MISS_ROUNDS - 1,
            "瞬态不可判定轮不得清掉已累计 streak"
        );
        // 恢复后的下一轮即达阈值。
        w.poll(&[obs("t1", Some("kimi-code"), HEALTH_UNRECOGNIZED)]);
        assert_eq!(w.take_pattern_health_reports().len(), 1);
    }

    /// review I3:真实 AgentExited(即使实例代号未知)必须清旧健康计数,
    /// 同名 agent 重启不得继承旧 streak 立即误报。
    #[test]
    fn pattern_health_agent_exit_clears_even_without_generation() {
        let mut w = watcher();
        for _ in 0..PATTERN_HEALTH_MISS_ROUNDS - 1 {
            w.poll(&[obs_no_generation(
                "t1",
                Some("kimi-code"),
                HEALTH_UNRECOGNIZED,
            )]);
        }
        // 连续两轮确认 None → AgentExited(FG_EXIT_DEBOUNCE_ROUNDS = 2)。
        w.poll(&[obs_no_generation("t1", None, HEALTH_UNRECOGNIZED)]);
        let events = w.poll(&[obs_no_generation("t1", None, HEALTH_UNRECOGNIZED)]);
        assert!(events
            .iter()
            .any(|event| matches!(event, InteractionEvent::AgentExited { .. })));
        assert!(
            w.pattern_health("t1").is_empty(),
            "AgentExited 必须清健康表(即使实例代号未知)"
        );
        // 同名 agent 重启:从 1 开始,不继承退出前的 29 轮。
        w.poll(&[obs_no_generation(
            "t1",
            Some("kimi-code"),
            HEALTH_UNRECOGNIZED,
        )]);
        assert!(w.take_pattern_health_reports().is_empty());
        assert_eq!(
            health_entry(&w, "t1", PatternCategory::Idle).consecutive_misses,
            1
        );
    }

    #[test]
    fn pattern_health_cleans_up_gone_tabs_and_identity_reset_reports_real_size() {
        let mut w = watcher();
        for _ in 0..PATTERN_HEALTH_MISS_ROUNDS {
            w.poll(&[obs("t1", Some("kimi-code"), HEALTH_UNRECOGNIZED)]);
        }
        assert_eq!(
            health_state(&w, "t1", PatternCategory::Idle),
            PatternHealthState::SuspectedDrift
        );
        // 识别不确定轮 = 不可判定:既不清也不计(身份恢复后计数器仍有效)。
        let mut unknown = obs("t1", None, HEALTH_UNRECOGNIZED);
        unknown.fg_unknown = Some(crate::agents::running::FgUnknown {
            pgid: None,
            reason: "no_fg_handle",
        });
        w.poll(&[unknown]);
        assert!(
            !w.pattern_health("t1").is_empty(),
            "识别不确定轮不得清健康表"
        );
        // 同 tab 换前台 Agent:旧计数作废,尺寸取当轮真实帧(不是 0×0)。
        let switched = obs("t1", Some("claude-code"), HEALTH_UNRECOGNIZED);
        w.poll(std::slice::from_ref(&switched));
        let idle = health_entry(&w, "t1", PatternCategory::Idle);
        assert_eq!(idle.agent_id, "claude-code");
        assert_eq!(idle.consecutive_misses, 0, "换代必须清旧计数");
        assert_eq!(idle.rows, switched.frame.rows, "换代不得伪造 0×0");
        assert_eq!(idle.cols, switched.frame.cols);
        // tab 消失:条目清空;重建不继承旧健康。
        w.poll(&[]);
        assert!(w.pattern_health("t1").is_empty());
    }

    /// review I3:多 tab 独立计数,命中只清自己的 streak。
    #[test]
    fn pattern_health_multi_tab_independent() {
        let mut w = watcher();
        for _ in 0..PATTERN_HEALTH_MISS_ROUNDS {
            w.poll(&[
                obs("t1", Some("kimi-code"), KIMI_IDLE),
                obs("t2", Some("claude-code"), HEALTH_UNRECOGNIZED),
            ]);
        }
        let reports = w.take_pattern_health_reports();
        assert_eq!(reports.len(), 1, "只有 t2 达阈值: {reports:?}");
        assert_eq!(reports[0].tab_id, "t2");
        assert_eq!(
            health_state(&w, "t1", PatternCategory::Idle),
            PatternHealthState::Healthy
        );
        assert_eq!(
            health_state(&w, "t2", PatternCategory::Idle),
            PatternHealthState::SuspectedDrift
        );
        // t2 命中只清 t2;t1 状态不受影响。
        w.poll(&[
            obs("t1", Some("kimi-code"), KIMI_IDLE),
            obs("t2", Some("claude-code"), "…\n ❯\n"),
        ]);
        assert!(w.take_pattern_health_reports().is_empty());
        assert_eq!(
            health_state(&w, "t2", PatternCategory::Idle),
            PatternHealthState::Healthy
        );
        assert_eq!(
            health_state(&w, "t1", PatternCategory::Idle),
            PatternHealthState::Healthy
        );
    }

    #[test]
    fn pattern_health_table_is_bounded_to_1024_category_entries() {
        let mut tracker = PatternHealthTracker::default();
        let frame = crate::pty::screen_frame::ScreenFrame::for_test(HEALTH_UNRECOGNIZED, 0);
        for i in 0..PATTERN_HEALTH_MAX_TABS + 50 {
            tracker.update(
                &format!("tab-{i}"),
                "kimi-code",
                Some("1:1"),
                &frame,
                PatternRoundFacts::default(),
                0,
            );
        }
        assert_eq!(tracker.tab_count(), PATTERN_HEALTH_MAX_TABS);
        let total: usize = (0..PATTERN_HEALTH_MAX_TABS)
            .map(|i| {
                tracker
                    .snapshots(&format!("tab-{}", PATTERN_HEALTH_MAX_TABS + 49 - i))
                    .len()
            })
            .sum();
        assert_eq!(total, PATTERN_HEALTH_MAX_ENTRIES);
        // 每个 tab 恒为固定 4 类。
        let any_tab = format!("tab-{}", PATTERN_HEALTH_MAX_TABS + 49);
        let entries = tracker.snapshots(&any_tab);
        assert_eq!(entries.len(), PATTERN_CATEGORY_COUNT);
        assert_eq!(entries[0].category, PatternCategory::Waiting);
        assert_eq!(entries[3].category, PatternCategory::Status);
        // 未知 tab 不伪造健康。
        assert!(tracker.snapshots("never-seen").is_empty());
    }

    /// 枚举容量边界不能靠声明顺序脆弱假设:index 必须对全部类别自洽。
    #[test]
    fn pattern_category_index_is_total() {
        for category in PatternCategory::ALL {
            assert_eq!(PatternCategory::ALL[category.index()], category);
        }
        assert_eq!(PatternCategory::ALL.len(), PATTERN_CATEGORY_COUNT);
    }

    #[test]
    fn pattern_health_counters_saturate() {
        let mut tracker = PatternHealthTracker::default();
        let frame = crate::pty::screen_frame::ScreenFrame::for_test(HEALTH_UNRECOGNIZED, 0);
        let facts = PatternRoundFacts::default();
        tracker.update("t1", "kimi-code", Some("1:1"), &frame, facts, 0);
        // 直接压到饱和边界(不能真跑 u32::MAX 轮)。
        {
            let tab = tracker.tabs.get_mut("t1").unwrap();
            tab.categories[PatternCategory::Idle.index()].misses = u32::MAX - 1;
        }
        for _ in 0..3 {
            tracker.update("t1", "kimi-code", Some("1:1"), &frame, facts, 0);
        }
        let idle = tracker
            .snapshots("t1")
            .into_iter()
            .find(|entry| entry.category == PatternCategory::Idle)
            .unwrap();
        assert_eq!(idle.consecutive_misses, u32::MAX, "计数必须 saturating");
        assert_eq!(idle.state, PatternHealthState::Degraded);
    }

    #[test]
    fn pattern_health_snapshots_carry_no_screen_text() {
        let mut w = watcher();
        for _ in 0..PATTERN_HEALTH_MISS_ROUNDS {
            w.poll(&[obs("t1", Some("kimi-code"), HEALTH_SECRET)]);
        }
        let wire = serde_json::to_string(&w.pattern_health("t1")).unwrap();
        assert!(!wire.contains("SECRETVALUE"), "健康快照不得含屏幕正文");
        assert!(!wire.contains("4416"), "健康快照不得含屏幕正文");
        assert!(!wire.contains("unrecognized"), "健康快照不得含屏幕正文");
        // 日志上报同样零正文。
        let reports = w.take_pattern_health_reports();
        assert!(!reports.is_empty());
        let wire = serde_json::to_string(
            &reports
                .iter()
                .map(|report| {
                    serde_json::json!({
                        "tab_id": report.tab_id,
                        "agent_id": report.agent_id,
                        "category": report.category,
                        "misses": report.misses,
                        "rows": report.rows,
                        "cols": report.cols,
                        "reason_code": report.reason_code,
                    })
                })
                .collect::<Vec<_>>(),
        )
        .unwrap();
        assert!(!wire.contains("SECRETVALUE"));
        assert!(!wire.contains("4416"));
        assert!(!wire.contains("unrecognized"));
        assert!(!wire.contains("screen"));
    }

    /// 带显式「未知实例代号」的观察(AgentExited 清理回归用)。
    fn obs_no_generation(tab: &str, agent: Option<&str>, tail: &str) -> TabObservation {
        TabObservation::from_frame(
            tab.into(),
            agent.map(Into::into),
            crate::pty::screen_frame::ScreenFrame::for_test_with_cursor(
                tail,
                0,
                fixture_cursor_row(agent, tail),
                4,
            ),
            None,
            None,
        )
    }

    // === Task 6(2026-11-23 spec):版本 / 尺寸 / 时序对照矩阵 ===
    //
    // 这里全部是**合成**矩阵:帧内容取自既有真实捕获常量,但列宽 / 行高
    // / resize 由测试侧重排,不是同一终端的真实录制。真实时间对齐语料
    // (PTY 帧与 Hook 事件同一时间轴)仍为 `sample_count=0 / not_measured`
    // (见验证记录)。本矩阵只用于两类确定性回归:
    //   1. 结构性不变量:非等待画面不报等待、宽布局下空闲 / 等待仍能给出
    //      证据、稳定空闲只报一次、resize 不发 Busy;
    //   2. 与 **a940df28(已包含 Task 1–5)的 post-refactor 回归快照**做
    //      **方向性不回头**比较(false_idle / missed_wait / 延迟不得变大);
    //      不是「改造前 / before-after」证据 —— 原始基线 SHA `3f530b2`
    //      当时没有兼容的时间对齐矩阵,无法做数值对比。
    //
    // 单 pane 矩阵**不测 cross-pane 归因**:它只有一条事件流,`wrong_pane`
    // 结构性恒 0,不能声称已覆盖跨 pane。跨 pane 只在专用双实例用例里用
    // 独立 marker 归属实际统计。
    //
    // 版本轴:读屏没有任何 CLI 版本输入 —— 未登记版本不会经过读屏层;
    // Hook 契约侧由阶段 1 的 `unknown_version_enable_and_repair_matrix_*` /
    // `contract_not_cli_version_gates_normalization` 覆盖,跨层由
    // `unregistered_compatibility_never_disables_screen_evidence` 验证。
    //
    // 合成重排不建模双宽字符(CJK 按 1 格计),也不模拟真实终端的软换行;
    // 列宽 / 短长屏结果只作当前实现的确定性探针,不是真实误报率。

    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
    struct ObservationMetrics {
        false_idle: u32,
        missed_wait: u32,
        false_wait: u32,
        /// 读屏没有中断事件变体,本矩阵不测中断;字段保留以匹配指标接口,
        /// 不参与任何「0 次 = 已证明」结论。
        missed_interrupt: u32,
        /// 单 pane 矩阵无法统计跨 pane 归因;专用双实例用例独立统计。
        wrong_pane: u32,
        /// 期望 Idle / Waiting 证据但本轮给出 Unknown 的轮数(不是百分比;
        /// 更多 Unknown 通常是更保守,不作为回退断言)。
        unknown_count: u32,
        sample_count: u32,
        /// 合成轮次 × `OBSERVATION_POLL_INTERVAL` 的**理论上界**,不是实测墙钟。
        max_delay_ms: u64,
    }

    impl ObservationMetrics {
        fn merge(&mut self, other: ObservationMetrics) {
            self.false_idle += other.false_idle;
            self.missed_wait += other.missed_wait;
            self.false_wait += other.false_wait;
            self.missed_interrupt += other.missed_interrupt;
            self.wrong_pane += other.wrong_pane;
            self.unknown_count += other.unknown_count;
            self.sample_count += other.sample_count;
            self.max_delay_ms = self.max_delay_ms.max(other.max_delay_ms);
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum GroundTruth {
        /// 画面应当稳定在空闲输入区。
        Idle,
        /// 画面在干活(含用户已排队但未提交的输入):不得报空闲。
        Working,
        /// 画面是活动等待/权限对话框。
        Waiting,
    }

    struct MatrixStep {
        obs: TabObservation,
        truth: GroundTruth,
    }

    /// 合成列宽 / 短长屏:硬折行后补齐到目标列宽(夹具不建模双宽字符与
    /// 真实折行;布局只为尺寸轴,不冒充真实终端录制)。
    fn matrix_rows(line: &str, width: usize) -> Vec<String> {
        let chars: Vec<char> = line.chars().collect();
        if chars.is_empty() {
            return vec![" ".repeat(width)];
        }
        chars
            .chunks(width)
            .map(|chunk| {
                let mut row: String = chunk.iter().collect();
                row.push_str(&" ".repeat(width.saturating_sub(row.chars().count())));
                row
            })
            .collect()
    }

    fn matrix_layout(text: &str, cols: u16, long: bool) -> String {
        let width = cols.max(1) as usize;
        let mut rows = Vec::new();
        if long {
            for index in 0..40 {
                rows.extend(matrix_rows(&format!("  history {index}"), width));
            }
        }
        for line in text.lines() {
            rows.extend(matrix_rows(line, width));
        }
        rows.join("\n")
    }

    /// 矩阵光标位置:与 `fixture_cursor_row` 同口径,但复用同一个 watcher
    /// (矩阵会构造上百帧,`watcher()` 每次都会重新解析 catalog)。opencode
    /// 的框锚是「底边 + footer」两处命中,光标再上移一行到框内内容行 ——
    /// 不把光标压在底边 / footer 上伪造 Empty(与 Task 3 有界盒区夹具同口径)。
    fn matrix_cursor(probe: &InteractionWatcher, agent: &str, text: &str) -> u16 {
        let lines: Vec<&str> = text.lines().collect();
        let row = match probe.idle_match_rows(agent, &lines).as_slice() {
            [] => 0,
            [only] => *only,
            [first, ..] => first.saturating_sub(1),
        };
        if agent == "opencode" {
            row.saturating_sub(1)
        } else {
            row
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn matrix_step(
        probe: &InteractionWatcher,
        tab: &str,
        agent: &str,
        text: &str,
        cols: u16,
        long: bool,
        generation: u64,
        instance_generation: &str,
        truth: GroundTruth,
    ) -> MatrixStep {
        let laid_out = matrix_layout(text, cols, long);
        let cursor = matrix_cursor(probe, agent, &laid_out);
        MatrixStep {
            obs: TabObservation::from_frame(
                tab.to_owned(),
                Some(agent.to_owned()),
                crate::pty::screen_frame::ScreenFrame::for_test_with_cursor(
                    laid_out, generation, cursor, 4,
                ),
                Some(instance_generation.to_owned()),
                None,
            ),
            truth,
        }
    }

    fn event_tab(event: &InteractionEvent) -> &str {
        match event {
            InteractionEvent::Waiting { tab_id, .. }
            | InteractionEvent::Resolved { tab_id }
            | InteractionEvent::Idle { tab_id, .. }
            | InteractionEvent::Busy { tab_id, .. }
            | InteractionEvent::AgentAppeared { tab_id, .. }
            | InteractionEvent::AgentExited { tab_id, .. }
            | InteractionEvent::StatusUpdate { tab_id, .. } => tab_id.as_str(),
        }
    }

    /// 逐轮喂观察并统计五类指标 + unknown 计数。`false_idle` 同时看事件与
    /// 只读投影(二者任一给出空闲都算);`missed_wait` 只检查「Waiting 起点
    /// 那一轮」是否真的产出 Waiting(持续等待不重复计)。
    fn measure_matrix(steps: &[MatrixStep]) -> (ObservationMetrics, Vec<InteractionEvent>) {
        let mut watcher = watcher();
        let mut metrics = ObservationMetrics::default();
        let mut events = Vec::new();
        let mut previous: Option<GroundTruth> = None;
        let mut run_start = 0usize;
        let poll_ms = OBSERVATION_POLL_INTERVAL.as_millis() as u64;
        for (index, step) in steps.iter().enumerate() {
            if previous != Some(step.truth) {
                run_start = index;
            }
            let round = watcher.poll(std::slice::from_ref(&step.obs));
            let observation = watcher.screen_activity(&step.obs.tab_id);
            metrics.sample_count += 1;
            let idle_event = round
                .iter()
                .any(|event| matches!(event, InteractionEvent::Idle { .. }));
            let waiting_event = round
                .iter()
                .any(|event| matches!(event, InteractionEvent::Waiting { .. }));
            match step.truth {
                GroundTruth::Working => {
                    if idle_event || observation.activity == ScreenActivity::IdleCandidate {
                        metrics.false_idle += 1;
                    }
                }
                GroundTruth::Idle => {
                    if observation.activity != ScreenActivity::IdleCandidate {
                        metrics.unknown_count += 1;
                    }
                }
                GroundTruth::Waiting => {
                    if observation.activity != ScreenActivity::Waiting {
                        metrics.unknown_count += 1;
                    }
                    if previous != Some(GroundTruth::Waiting) && !waiting_event {
                        metrics.missed_wait += 1;
                    }
                }
            }
            if step.truth != GroundTruth::Waiting && waiting_event {
                metrics.false_wait += 1;
            }
            if (step.truth == GroundTruth::Idle && idle_event)
                || (step.truth == GroundTruth::Waiting && waiting_event)
            {
                let delay = (index - run_start) as u64 * poll_ms;
                metrics.max_delay_ms = metrics.max_delay_ms.max(delay);
            }
            previous = Some(step.truth);
            events.extend(round);
        }
        (metrics, events)
    }

    fn matrix_metrics_line(label: &str, metrics: ObservationMetrics) -> String {
        // 单 pane 矩阵不测 wrong_pane / interrupt;这里显式写 not_measured,
        // 不把结构性 0 冒充「已验证 0 次」。
        format!(
            "{label} false_idle={} missed_wait={} false_wait={} missed_interrupt=not_measured wrong_pane=not_measured(single-pane) unknown={} samples={} max_delay_ms={}",
            metrics.false_idle,
            metrics.missed_wait,
            metrics.false_wait,
            metrics.unknown_count,
            metrics.sample_count,
            metrics.max_delay_ms,
        )
    }

    struct MatrixAgent {
        id: &'static str,
        idle: &'static str,
        waiting: &'static str,
        waiting_second: &'static str,
        working_static: &'static str,
        working_a: &'static str,
        working_b: &'static str,
        queued: &'static str,
    }

    fn matrix_agents() -> [MatrixAgent; 4] {
        [
            MatrixAgent {
                id: "kimi-code",
                idle: KIMI_IDLE_REAL,
                waiting: KIMI_APPROVAL,
                waiting_second: KIMI_QUESTION_REAL,
                // 真实捕获:`[2 tasks running]` 静态后台槽。
                working_static: KIMI_IDLE_TASKS_RUNNING,
                working_a: KIMI_GOAL_ACTIVE_A,
                working_b: KIMI_GOAL_ACTIVE_B,
                queued: KIMI_QUEUED_INPUT,
            },
            MatrixAgent {
                id: "claude-code",
                idle: CLAUDE_IDLE_REAL,
                waiting: CLAUDE_PLAN_APPROVAL,
                waiting_second: CLAUDE_ASK_QUESTION,
                working_static: CLAUDE_WORKING_STATIC,
                working_a: CLAUDE_WORKING_A,
                working_b: CLAUDE_WORKING_B,
                queued: CLAUDE_QUEUED_INPUT,
            },
            MatrixAgent {
                id: "codex",
                idle: CODEX_IDLE_REAL_0166,
                waiting: CODEX_APPROVAL_REAL,
                waiting_second: CODEX_PATCH_APPROVAL,
                working_static: CODEX_WORKING_STATIC,
                working_a: CODEX_WORKING_A,
                working_b: CODEX_WORKING_B,
                queued: CODEX_QUEUED_INPUT,
            },
            MatrixAgent {
                id: "opencode",
                idle: OPENCODE_IDLE_BOUNDED,
                waiting: OPENCODE_APPROVAL_REAL,
                waiting_second: OPENCODE_QUESTION,
                working_static: OPENCODE_WORKING_STATIC,
                working_a: OPENCODE_WORKING_A,
                working_b: OPENCODE_WORKING_B,
                queued: OPENCODE_QUEUED_INPUT,
            },
        ]
    }

    // 合成工作帧(形状取自各 Agent 真实帧;没有真实「静止工作中」语料,
    // 因此这些帧的结果只算 synthetic fixture 计数,不能当真实 false_idle 率)。
    //
    // Codex 的冻结计时尤其不是真实形态:真实 0.166 的 `Working (Ns)` 每秒
    // 推进,`codex_0166_local_stub_busy_to_idle_reports_once` 已用
    // [2,4,6,8,10,12] 的真实 tick 证据锁定;这里冻结 0s 只为构造「无 busy
    // veto 且完全静止」的探针。
    const KIMI_GOAL_ACTIVE_A: &str = "╭──────────────────────────────────────────╮\n│ >                                        │\n╰──────────────────────────────────────────╯\nK3 thinking: high  [goal ● active 12s]  …/proj\ncontext: 1% (10k/1M)";
    const KIMI_GOAL_ACTIVE_B: &str = "╭──────────────────────────────────────────╮\n│ >                                        │\n╰──────────────────────────────────────────╯\nK3 thinking: high  [goal ● active 14s]  …/proj\ncontext: 1% (10k/1M)";
    const KIMI_QUEUED_INPUT: &str = "╭──────────────────────────────────────────╮\n│ > 修复这个 bug                           │\n╰──────────────────────────────────────────╯\nK3 thinking: high  …/proj\ncontext: 0% (0/1M)";

    const CLAUDE_WORKING_STATIC: &str = "✻ Thinking…\n──────────────────────────────────────────────────────────\n❯ \n──────────────────────────────────────────────────────────\n  ⏵⏵ auto mode on (shift+tab to cycle)";
    const CLAUDE_WORKING_A: &str = "✻ Thinking… (1s · esc to interrupt)\n──────────────────────────────────────────────────────────\n❯ \n──────────────────────────────────────────────────────────\n  ⏵⏵ auto mode on (shift+tab to cycle)";
    const CLAUDE_WORKING_B: &str = "✻ Thinking… (3s · esc to interrupt)\n──────────────────────────────────────────────────────────\n❯ \n──────────────────────────────────────────────────────────\n  ⏵⏵ auto mode on (shift+tab to cycle)";
    const CLAUDE_QUEUED_INPUT: &str = "● 我先跑测试。\n──────────────────────────────────────────────────────────\n❯ 修复这个 bug\n──────────────────────────────────────────────────────────\n  ⏵⏵ auto mode on (shift+tab to cycle)";

    const CODEX_WORKING_STATIC: &str = "• Working (0s • esc to interrupt)\n \n \n› Ask Codex to do anything\n \n  gpt-5.4 default · /private/tmp/codex-probe/project";
    const CODEX_WORKING_A: &str = "• Working (2s • esc to interrupt)\n \n \n› Ask Codex to do anything\n \n  gpt-5.4 default · /private/tmp/codex-probe/project";
    const CODEX_WORKING_B: &str = "• Working (4s • esc to interrupt)\n \n \n› Ask Codex to do anything\n \n  gpt-5.4 default · /private/tmp/codex-probe/project";
    const CODEX_QUEUED_INPUT: &str =
        "• Done.\n \n \n› 修复这个 bug\n \n  gpt-5.4 default · /private/tmp/codex-probe/project";

    const OPENCODE_WORKING_STATIC: &str = "  ┃  hi\n  ┃  Working…\n\n  ┃\n  ┃  Build · DeepSeek V4 Flash (2x usage)\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n   /Users/example/Downloads/github/example-project    8.5K (1%) · $0.00  ctrl+p commands";
    const OPENCODE_WORKING_A: &str = "  ┃  hi\n  ┃  Working… (2s)\n\n  ┃\n  ┃  Build · DeepSeek V4 Flash (2x usage)\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n   /Users/example/Downloads/github/example-project    8.5K (1%) · $0.00  ctrl+p commands";
    const OPENCODE_WORKING_B: &str = "  ┃  hi\n  ┃  Working… (4s)\n\n  ┃\n  ┃  Build · DeepSeek V4 Flash (2x usage)\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n   /Users/example/Downloads/github/example-project    8.5K (1%) · $0.00  ctrl+p commands";
    const OPENCODE_QUEUED_INPUT: &str = "  ┃  hi\n\n  ┃  fix the bug\n  ┃\n  ┃  Build · DeepSeek V4 Flash (2x usage)\n  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n   /Users/example/Downloads/github/example-project    8.5K (1%) · $0.00  ctrl+p commands";

    fn idle_scenario(
        probe: &InteractionWatcher,
        agent: &MatrixAgent,
        cols: u16,
        long: bool,
    ) -> Vec<MatrixStep> {
        (0..IDLE_THRESHOLD + 2)
            .map(|_| {
                matrix_step(
                    probe,
                    "t1",
                    agent.id,
                    agent.idle,
                    cols,
                    long,
                    0,
                    "1:1",
                    GroundTruth::Idle,
                )
            })
            .collect()
    }

    fn waiting_scenario(
        probe: &InteractionWatcher,
        agent: &MatrixAgent,
        cols: u16,
        long: bool,
    ) -> Vec<MatrixStep> {
        vec![
            matrix_step(
                probe,
                "t1",
                agent.id,
                agent.waiting,
                cols,
                long,
                0,
                "1:1",
                GroundTruth::Waiting,
            ),
            matrix_step(
                probe,
                "t1",
                agent.id,
                agent.waiting,
                cols,
                long,
                0,
                "1:1",
                GroundTruth::Waiting,
            ),
        ]
    }

    fn working_static_scenario(
        probe: &InteractionWatcher,
        agent: &MatrixAgent,
        cols: u16,
        long: bool,
    ) -> Vec<MatrixStep> {
        (0..IDLE_THRESHOLD + 3)
            .map(|_| {
                matrix_step(
                    probe,
                    "t1",
                    agent.id,
                    agent.working_static,
                    cols,
                    long,
                    0,
                    "1:1",
                    GroundTruth::Working,
                )
            })
            .collect()
    }

    /// 合成矩阵:每 Agent × 24/40/53/80/120/200 列 × 短/长屏 ×
    /// 空闲 / 等待 / 静态工作,加一档时序场景。断言只覆盖结构性不变量与
    /// **post-refactor 回归快照的方向性不回头**,不把列宽重排结果当真实
    /// 终端准确率,也不声称单 pane 矩阵覆盖了跨 pane 归因。
    #[test]
    fn synthetic_screen_observation_matrix_meets_post_refactor_snapshot() {
        let probe = watcher();
        let widths = [24u16, 40, 53, 80, 120, 200];
        let mut rows: Vec<(String, ObservationMetrics)> = Vec::new();
        let mut total = ObservationMetrics::default();
        for agent in matrix_agents() {
            let mut per_agent = ObservationMetrics::default();
            let mut narrow: [Option<ObservationMetrics>; 3] = [None, None, None];
            for &width in &widths {
                for &long in &[false, true] {
                    let scenarios = [
                        ("idle", idle_scenario(&probe, &agent, width, long)),
                        ("waiting", waiting_scenario(&probe, &agent, width, long)),
                        (
                            "working",
                            working_static_scenario(&probe, &agent, width, long),
                        ),
                    ];
                    for (label, steps) in scenarios {
                        let (metrics, events) = measure_matrix(&steps);
                        assert_eq!(
                            metrics.false_wait, 0,
                            "{} w={width} long={long} {label}: 非等待画面不得报等待",
                            agent.id
                        );
                        if width >= 120 {
                            match label {
                                "idle" => {
                                    // 稳定性阈值内(前 IDLE_THRESHOLD 轮)不可能是
                                    // IdleCandidate,这里只要求真正发出一次 Idle。
                                    assert_eq!(
                                        events
                                            .iter()
                                            .filter(|event| matches!(
                                                event,
                                                InteractionEvent::Idle { .. }
                                            ))
                                            .count(),
                                        1,
                                        "{} w={width} long={long}: 稳定空闲只报一次 Idle",
                                        agent.id
                                    );
                                }
                                "waiting" => {
                                    assert_eq!(
                                        metrics.missed_wait, 0,
                                        "{} w={width} long={long}: 宽布局审批帧必须检出 Waiting",
                                        agent.id
                                    );
                                    assert_eq!(
                                        metrics.unknown_count, 0,
                                        "{} w={width} long={long}: 等待帧每轮都必须投影 Waiting",
                                        agent.id
                                    );
                                    assert_eq!(
                                        events
                                            .iter()
                                            .filter(|event| matches!(
                                                event,
                                                InteractionEvent::Waiting { .. }
                                            ))
                                            .count(),
                                        1,
                                        "{} w={width} long={long}: 同一等待不重复报",
                                        agent.id
                                    );
                                }
                                _ => {}
                            }
                        }
                        // Kimi 的静态后台槽是真实帧 + 真实 busy veto:
                        // 宽布局下必须压住 false_idle(窄布局的截断另计)。
                        if agent.id == "kimi-code" && label == "working" && width >= 120 {
                            assert_eq!(
                                metrics.false_idle, 0,
                                "Kimi 真实 `[N tasks running]` 帧必须无 false_idle"
                            );
                        }
                        if width == 24 {
                            let slot = match label {
                                "idle" => 0,
                                "waiting" => 1,
                                _ => 2,
                            };
                            // 短屏与长屏各跑一次:合并成同一行(2× 轮次),
                            // 标签只声明列宽,不假装只测了一种行高。
                            narrow[slot] = Some(match narrow[slot] {
                                Some(mut merged) => {
                                    merged.merge(metrics);
                                    merged
                                }
                                None => metrics,
                            });
                        }
                        per_agent.merge(metrics);
                    }
                }
            }
            // 时序场景(80 列短屏):等待→解决、连续不同权限、spinner、
            // 排队输入、resize。
            let mut resolve = vec![matrix_step(
                &probe,
                "t1",
                agent.id,
                agent.waiting,
                80,
                false,
                0,
                "1:1",
                GroundTruth::Waiting,
            )];
            for _ in 0..IDLE_THRESHOLD + 2 {
                resolve.push(matrix_step(
                    &probe,
                    "t1",
                    agent.id,
                    agent.idle,
                    80,
                    false,
                    0,
                    "1:1",
                    GroundTruth::Idle,
                ));
            }
            let (metrics, events) = measure_matrix(&resolve);
            assert_eq!(metrics.false_wait, 0, "{} 解决后不得再报等待", agent.id);
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, InteractionEvent::Resolved { .. }))
                    .count(),
                1,
                "{} 等待结束后必须报一次 Resolved",
                agent.id
            );
            per_agent.merge(metrics);

            let consecutive = vec![
                matrix_step(
                    &probe,
                    "t1",
                    agent.id,
                    agent.waiting,
                    80,
                    false,
                    0,
                    "1:1",
                    GroundTruth::Waiting,
                ),
                matrix_step(
                    &probe,
                    "t1",
                    agent.id,
                    agent.waiting_second,
                    80,
                    false,
                    0,
                    "1:1",
                    GroundTruth::Waiting,
                ),
            ];
            let (metrics, events) = measure_matrix(&consecutive);
            assert_eq!(metrics.false_wait, 0);
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, InteractionEvent::Waiting { .. }))
                    .count(),
                2,
                "{} 连续不同权限请求必须各报一次 Waiting",
                agent.id
            );
            per_agent.merge(metrics);

            let spinner = (0..8)
                .map(|index| {
                    matrix_step(
                        &probe,
                        "t1",
                        agent.id,
                        if index % 2 == 0 {
                            agent.working_a
                        } else {
                            agent.working_b
                        },
                        80,
                        false,
                        0,
                        "1:1",
                        GroundTruth::Working,
                    )
                })
                .collect::<Vec<_>>();
            let (metrics, _) = measure_matrix(&spinner);
            assert_eq!(
                metrics.false_idle, 0,
                "{} 动态 spinner 不得报空闲",
                agent.id
            );
            per_agent.merge(metrics);

            let queued = (0..IDLE_THRESHOLD + 3)
                .map(|_| {
                    matrix_step(
                        &probe,
                        "t1",
                        agent.id,
                        agent.queued,
                        80,
                        false,
                        0,
                        "1:1",
                        GroundTruth::Working,
                    )
                })
                .collect::<Vec<_>>();
            let (metrics, _) = measure_matrix(&queued);
            assert_eq!(
                metrics.false_idle, 0,
                "{} 排队未提交的输入不得被当成空闲",
                agent.id
            );
            per_agent.merge(metrics);

            let mut resize = vec![matrix_step(
                &probe,
                "t1",
                agent.id,
                agent.idle,
                80,
                false,
                0,
                "1:1",
                GroundTruth::Idle,
            )];
            for _ in 0..IDLE_THRESHOLD + 2 {
                resize.push(matrix_step(
                    &probe,
                    "t1",
                    agent.id,
                    agent.idle,
                    80,
                    false,
                    1,
                    "1:1",
                    GroundTruth::Idle,
                ));
            }
            let (metrics, events) = measure_matrix(&resize);
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, InteractionEvent::Busy { .. })),
                "{} resize 重排不得被当成开工发 Busy",
                agent.id
            );
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, InteractionEvent::Idle { .. })),
                "{} resize 后重新稳定仍必须给出 Idle",
                agent.id
            );
            per_agent.merge(metrics);

            rows.push((format!("agent:{}", agent.id), per_agent));
            for (slot, label) in ["idle", "waiting", "working"].iter().enumerate() {
                if let Some(metrics) = narrow[slot] {
                    rows.push((format!("{}@{label}:w24", agent.id), metrics));
                }
            }
            total.merge(per_agent);
        }
        let observed: Vec<String> = rows
            .iter()
            .map(|(label, metrics)| matrix_metrics_line(label, *metrics))
            .collect();
        for line in &observed {
            println!("TASK6_SYNTHETIC {line}");
        }
        println!("TASK6_SYNTHETIC {}", matrix_metrics_line("total", total));
        assert_matrix_within_post_refactor_snapshot(&rows, total);
    }

    /// a940df28(已包含 Task 1–5)测得的 **post-refactor 回归快照**:只作
    /// 方向性不回头与结构形状锁,不是改造前 / before-after 证据;也没有与
    /// 原始基线 `3f530b2` 的数值对比(当时没有兼容的时间对齐矩阵)。
    ///
    /// 非零 `false_idle` 是**fixture 计数**,不是风险率:claude / codex /
    /// opencode 目录没有 `busy_patterns`,而这里的「静止工作帧」是合成冻结帧
    /// (Codex 的真实 `Working (Ns)` 计时行每秒变化,见
    /// `codex_0166_local_stub_busy_to_idle_reports_once` 的
    /// [2,4,6,8,10,12] 真实 tick 证据)。`missed_interrupt` 恒未测。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct MatrixSnapshot {
        label: &'static str,
        false_idle: u32,
        missed_wait: u32,
        false_wait: u32,
        unknown_count: u32,
        sample_count: u32,
        max_delay_ms: u64,
    }

    const POST_REFACTOR_SNAPSHOT: &[MatrixSnapshot] = &[
        MatrixSnapshot {
            label: "agent:kimi-code",
            false_idle: 0,
            missed_wait: 0,
            false_wait: 0,
            unknown_count: 69,
            sample_count: 211,
            max_delay_ms: 10000,
        },
        MatrixSnapshot {
            label: "kimi-code@idle:w24",
            false_idle: 0,
            missed_wait: 0,
            false_wait: 0,
            unknown_count: 12,
            sample_count: 12,
            max_delay_ms: 0,
        },
        MatrixSnapshot {
            label: "kimi-code@waiting:w24",
            false_idle: 0,
            missed_wait: 0,
            false_wait: 0,
            unknown_count: 0,
            sample_count: 4,
            max_delay_ms: 0,
        },
        MatrixSnapshot {
            label: "kimi-code@working:w24",
            false_idle: 0,
            missed_wait: 0,
            false_wait: 0,
            unknown_count: 0,
            sample_count: 14,
            max_delay_ms: 0,
        },
        MatrixSnapshot {
            label: "agent:claude-code",
            false_idle: 36,
            missed_wait: 2,
            false_wait: 0,
            unknown_count: 61,
            sample_count: 211,
            max_delay_ms: 10000,
        },
        MatrixSnapshot {
            label: "claude-code@idle:w24",
            false_idle: 0,
            missed_wait: 0,
            false_wait: 0,
            unknown_count: 8,
            sample_count: 12,
            max_delay_ms: 8000,
        },
        MatrixSnapshot {
            label: "claude-code@waiting:w24",
            false_idle: 0,
            missed_wait: 2,
            false_wait: 0,
            unknown_count: 4,
            sample_count: 4,
            max_delay_ms: 0,
        },
        MatrixSnapshot {
            label: "claude-code@working:w24",
            false_idle: 6,
            missed_wait: 0,
            false_wait: 0,
            unknown_count: 0,
            sample_count: 14,
            max_delay_ms: 0,
        },
        MatrixSnapshot {
            label: "agent:codex",
            false_idle: 30,
            missed_wait: 4,
            false_wait: 0,
            unknown_count: 69,
            sample_count: 211,
            max_delay_ms: 10000,
        },
        MatrixSnapshot {
            label: "codex@idle:w24",
            false_idle: 0,
            missed_wait: 0,
            false_wait: 0,
            unknown_count: 12,
            sample_count: 12,
            max_delay_ms: 0,
        },
        MatrixSnapshot {
            label: "codex@waiting:w24",
            false_idle: 0,
            missed_wait: 2,
            false_wait: 0,
            unknown_count: 4,
            sample_count: 4,
            max_delay_ms: 0,
        },
        MatrixSnapshot {
            label: "codex@working:w24",
            false_idle: 0,
            missed_wait: 0,
            false_wait: 0,
            unknown_count: 0,
            sample_count: 14,
            max_delay_ms: 0,
        },
        MatrixSnapshot {
            label: "agent:opencode",
            false_idle: 24,
            missed_wait: 2,
            false_wait: 0,
            unknown_count: 69,
            sample_count: 211,
            max_delay_ms: 10000,
        },
        MatrixSnapshot {
            label: "opencode@idle:w24",
            false_idle: 0,
            missed_wait: 0,
            false_wait: 0,
            unknown_count: 12,
            sample_count: 12,
            max_delay_ms: 0,
        },
        MatrixSnapshot {
            label: "opencode@waiting:w24",
            false_idle: 0,
            missed_wait: 2,
            false_wait: 0,
            unknown_count: 4,
            sample_count: 4,
            max_delay_ms: 0,
        },
        MatrixSnapshot {
            label: "opencode@working:w24",
            false_idle: 0,
            missed_wait: 0,
            false_wait: 0,
            unknown_count: 0,
            sample_count: 14,
            max_delay_ms: 0,
        },
    ];

    const POST_REFACTOR_SNAPSHOT_TOTAL: MatrixSnapshot = MatrixSnapshot {
        label: "total",
        false_idle: 90,
        missed_wait: 8,
        false_wait: 0,
        unknown_count: 268,
        sample_count: 844,
        max_delay_ms: 10000,
    };

    /// 方向性不回头:false_idle / missed_wait / 延迟不得比 post-refactor
    /// 快照更差;样本形状与 `false_wait=0` 是结构断言。`unknown_count` 只
    /// 打印,不做回退断言(更多 Unknown 通常是更保守的降级)。
    fn assert_matrix_within_post_refactor_snapshot(
        rows: &[(String, ObservationMetrics)],
        total: ObservationMetrics,
    ) {
        assert_eq!(
            rows.len(),
            POST_REFACTOR_SNAPSHOT.len(),
            "矩阵行数变化:必须先重测并显式更新快照"
        );
        for ((label, metrics), snapshot) in rows.iter().zip(POST_REFACTOR_SNAPSHOT) {
            assert_eq!(
                label.as_str(),
                snapshot.label,
                "矩阵行顺序 / 形状变化:必须先重测并显式更新快照"
            );
            assert_eq!(
                metrics.sample_count, snapshot.sample_count,
                "{} 的样本形状变化:必须先重测并显式更新快照",
                snapshot.label
            );
            assert!(
                metrics.false_idle <= snapshot.false_idle,
                "{} false_idle 回退({} > 快照 {})",
                snapshot.label,
                metrics.false_idle,
                snapshot.false_idle
            );
            assert!(
                metrics.missed_wait <= snapshot.missed_wait,
                "{} missed_wait 回退({} > 快照 {})",
                snapshot.label,
                metrics.missed_wait,
                snapshot.missed_wait
            );
            assert_eq!(
                metrics.false_wait, 0,
                "{} false_wait 必须为 0",
                snapshot.label
            );
            assert!(
                metrics.max_delay_ms <= snapshot.max_delay_ms,
                "{} 合成延迟上界回退({} > 快照 {})",
                snapshot.label,
                metrics.max_delay_ms,
                snapshot.max_delay_ms
            );
        }
        assert_eq!(
            total.sample_count, POST_REFACTOR_SNAPSHOT_TOTAL.sample_count,
            "合计样本形状变化:必须先重测并显式更新快照"
        );
        assert!(
            total.false_idle <= POST_REFACTOR_SNAPSHOT_TOTAL.false_idle,
            "合计 false_idle 回退({} > 快照 {})",
            total.false_idle,
            POST_REFACTOR_SNAPSHOT_TOTAL.false_idle
        );
        assert!(
            total.missed_wait <= POST_REFACTOR_SNAPSHOT_TOTAL.missed_wait,
            "合计 missed_wait 回退({} > 快照 {})",
            total.missed_wait,
            POST_REFACTOR_SNAPSHOT_TOTAL.missed_wait
        );
        assert_eq!(total.false_wait, 0, "合计 false_wait 必须为 0");
        assert!(
            total.max_delay_ms <= POST_REFACTOR_SNAPSHOT_TOTAL.max_delay_ms,
            "合计合成延迟上界回退({} > 快照 {})",
            total.max_delay_ms,
            POST_REFACTOR_SNAPSHOT_TOTAL.max_delay_ms
        );
    }

    struct MatrixGap {
        dimension: &'static str,
        measured: bool,
        sample_count: u32,
        reason: &'static str,
    }

    /// 真实语料维度:全部未测(0 样本),不得写成 0% 或 0 次。
    const TASK6_GAPS: &[MatrixGap] = &[
        MatrixGap {
            dimension: "real-adjacent-cli-versions",
            measured: false,
            sample_count: 0,
            reason: "四家相邻版本的同任务时间对齐语料未采集",
        },
        MatrixGap {
            dimension: "real-widths-short-long-inline-alt",
            measured: false,
            sample_count: 0,
            reason: "列宽 / 短长屏由测试侧重排;只有帧内容来自真实捕获",
        },
        MatrixGap {
            dimension: "real-version-registered-unregistered-screen",
            measured: false,
            sample_count: 0,
            reason: "未登记版本没有真实屏幕语料;读屏层本身无版本输入",
        },
        MatrixGap {
            dimension: "stop-continue",
            measured: false,
            sample_count: 0,
            reason: "Stop Hook 的继续要求没有对应屏幕帧,读屏不推断",
        },
        MatrixGap {
            dimension: "user-interrupt",
            measured: false,
            sample_count: 0,
            reason: "读屏没有中断事件变体;中断只由原生 Hook 表达",
        },
        MatrixGap {
            dimension: "same-cwd-two-instances",
            measured: false,
            sample_count: 0,
            reason: "无同 cwd 真实双实例录制,只有合成双 tab 归因测试",
        },
        MatrixGap {
            dimension: "codex-in-session-idle-placeholder",
            measured: false,
            sample_count: 0,
            reason: "Codex 0.166 in-session 空闲占位假设未真机验证",
        },
        MatrixGap {
            dimension: "opencode-real-cursor-row",
            measured: false,
            sample_count: 0,
            reason: "真实空输入光标行位待 kaya-verify 验收",
        },
    ];

    /// 真实语料缺口必须是显式的未测记录,且报告行不得把结构性 0 冒充
    /// 「已验证 0 次」。实际 live 段的测量状态由
    /// `agent_runtime::live::validate_screen_observation_section` 校验;
    /// 这里只锁合成矩阵自己的报告口径与缺口清单。
    #[test]
    fn screen_matrix_documents_real_corpus_gaps_as_unmeasured() {
        let expected = [
            "real-adjacent-cli-versions",
            "real-widths-short-long-inline-alt",
            "real-version-registered-unregistered-screen",
            "stop-continue",
            "user-interrupt",
            "same-cwd-two-instances",
            "codex-in-session-idle-placeholder",
            "opencode-real-cursor-row",
        ];
        assert_eq!(
            TASK6_GAPS
                .iter()
                .map(|gap| gap.dimension)
                .collect::<Vec<_>>(),
            expected,
            "真实语料缺口清单不得静默删除"
        );
        for gap in TASK6_GAPS {
            assert!(!gap.reason.is_empty());
            assert!(
                !gap.measured,
                "{} 没有真实语料,不得标 measured",
                gap.dimension
            );
            assert_eq!(
                gap.sample_count, 0,
                "{} 未测维度不得伪造样本",
                gap.dimension
            );
        }
        let line = matrix_metrics_line("probe", ObservationMetrics::default());
        assert!(line.contains("missed_interrupt=not_measured"));
        assert!(line.contains("wrong_pane=not_measured(single-pane)"));
        // 读屏事件枚举里没有中断 / Stop 继续变体:新增变体会让本匹配编译失败,
        // 迫使重新评估是否把屏幕推断当成完成 / 中断结论。
        let sample = InteractionEvent::Idle {
            tab_id: "t".into(),
            agent_id: "a".into(),
            excerpt: String::new(),
        };
        match sample {
            InteractionEvent::Waiting { .. }
            | InteractionEvent::Resolved { .. }
            | InteractionEvent::Idle { .. }
            | InteractionEvent::Busy { .. }
            | InteractionEvent::AgentAppeared { .. }
            | InteractionEvent::AgentExited { .. }
            | InteractionEvent::StatusUpdate { .. } => (),
        }
    }

    /// 同 cwd 两个同类实例:用帧内**独立 marker**(各自画面里的输出来源行)
    /// 反查事件真实归属,而不是按事件自身的 tab 反推期望值。`wrong_pane`
    /// 只在 marker 与事件 tab 不一致时增加,是实际错误归因计数;不以结构性
    /// 恒零冒充跨 pane 覆盖。
    #[test]
    fn two_same_cwd_instances_never_cross_attribute_screen_evidence() {
        let probe = watcher();
        let mut watcher = watcher();
        let first_text = format!("tab-one-output\n{KIMI_IDLE_REAL}");
        let second_text = format!("tab-two-output\n{KIMI_IDLE_REAL}");
        let first = matrix_step(
            &probe,
            "t1",
            "kimi-code",
            &first_text,
            80,
            false,
            0,
            "1:1",
            GroundTruth::Idle,
        );
        let second = matrix_step(
            &probe,
            "t2",
            "kimi-code",
            &second_text,
            80,
            false,
            0,
            "2:1",
            GroundTruth::Idle,
        );
        let observation = |source: &TabObservation| {
            TabObservation::from_frame(
                source.tab_id.clone(),
                source.agent_id.clone(),
                source.frame.clone(),
                source.instance_generation.clone(),
                None,
            )
        };
        let mut wrong_pane = 0u32;
        let mut idles_per_tab = [0u32; 2];
        for _ in 0..IDLE_THRESHOLD + 2 {
            let events = watcher.poll(&[observation(&first.obs), observation(&second.obs)]);
            for event in &events {
                let tab = event_tab(event);
                assert!(
                    tab == "t1" || tab == "t2",
                    "事件 tab 必须来自本轮输入集合: {tab}"
                );
                let excerpt = match event {
                    InteractionEvent::Idle { excerpt, .. }
                    | InteractionEvent::Busy { excerpt, .. } => Some(excerpt.as_str()),
                    _ => None,
                };
                if let Some(excerpt) = excerpt {
                    let owner = if excerpt.contains("tab-one-output") {
                        Some("t1")
                    } else if excerpt.contains("tab-two-output") {
                        Some("t2")
                    } else {
                        None
                    };
                    assert!(
                        owner.is_some(),
                        "事件摘要必须保留来源 marker,否则无法独立归属: {excerpt:?}"
                    );
                    if owner != Some(tab) {
                        wrong_pane += 1;
                    }
                }
                if matches!(event, InteractionEvent::Idle { .. }) {
                    if tab == "t1" {
                        idles_per_tab[0] += 1;
                    } else {
                        idles_per_tab[1] += 1;
                    }
                }
            }
            assert_eq!(
                watcher.screen_activity("t1").frame_fingerprint,
                first.obs.frame.frame_fingerprint,
                "t1 的观察不得被 t2 的帧覆盖"
            );
            assert_eq!(
                watcher.screen_activity("t2").frame_fingerprint,
                second.obs.frame.frame_fingerprint,
                "t2 的观察不得被 t1 的帧覆盖"
            );
        }
        assert_eq!(wrong_pane, 0, "marker 与事件 tab 必须逐条一致");
        assert_eq!(idles_per_tab, [1, 1], "两个 tab 各自报一次 Idle,互不顶替");
        let proof_one = watcher
            .runtime_idle_proof(&first.obs)
            .expect("t1 有自己的空闲证明");
        assert!(proof_one.matches(
            "kimi-code",
            "1:1",
            &first.obs.frame.tail(OBSERVATION_TAIL_LINES),
            0
        ));
        assert!(!proof_one.matches(
            "kimi-code",
            "2:1",
            &second.obs.frame.tail(OBSERVATION_TAIL_LINES),
            0
        ));
        let proof_two = watcher
            .runtime_idle_proof(&second.obs)
            .expect("t2 有自己的空闲证明");
        assert!(proof_two.matches(
            "kimi-code",
            "2:1",
            &second.obs.frame.tail(OBSERVATION_TAIL_LINES),
            0
        ));
        // 空闲段已报告后,继续稳定不得重复 Idle(两个 tab 都不重复)。
        let idles = watcher
            .poll(&[observation(&first.obs), observation(&second.obs)])
            .iter()
            .filter(|event| matches!(event, InteractionEvent::Idle { .. }))
            .count();
        assert_eq!(idles, 0, "空闲段已报告后不得重复 Idle");
    }
}
