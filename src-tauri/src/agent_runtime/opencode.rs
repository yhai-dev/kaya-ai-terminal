//! OpenCode 原生运行时适配器(2026-10-29,spec §6.3)。
//!
//! 实测依据(本机 OpenCode 1.19.5 → 隔离沙箱里的真实 PTY 帧,
//! 2026-11-06;未发送模型回合):
//!
//! - `/models` 打开 `Select model` 对话框(模态弹层):标题行、顶部
//!   `Search` 输入框、下面按 **provider 分组**列出模型行,当前模型行带
//!   `●`;
//! - **行焦点用背景色渲染**(实测焦点行背景 = 索引色 216,弹层本体背景 =
//!   233),**纯文本画面里没有焦点标记** —— 所以模型字段的证据只能来自
//!   **样式帧**(单元格背景);
//! - `●`(当前模型)与**焦点行**是**两件事**:实测按一次 ↓ 之后,焦点
//!   背景从 `●` 那一行**移到了下一行**,`●` 留在原行 —— 拿 `●`
//!   当焦点会把 Enter 提交到**别的模型**上;
//! - 焦点行可以在**可见区之外**(列表滚动时)—— 焦点证据缺失时**不**猜,
//!   改用对话框自带的 `Search` 框把目标行**捞进**可见区,再按样式证据
//!   定位;
//! - 状态栏 `build · <model> <provider> [· <variant>]`(实测):
//!   model 段 = `<模型显示名> <provider 名>` —— 生产上模型显示名是
//!   **目录里的完整行锚点**(`provider 名 (模型 id)`),见
//!   `agent_config::opencode_apply` 写入的 `models[].name`。
//!
//! **模型字段为什么曾经不支持**:对话框的行焦点是背景色,纯文本画面里
//! 表达不出来 —— 没法证明 Enter 会落在哪一行(fail closed,spec §6.2)。
//! 2026-11-06 起,**样式帧**(正文 + 逐格背景 + resize 代际,同一次采样)
//! 让焦点可证,模型字段才具备开放条件。
//!
//! 变体 / agent 的**具体取值表**随 provider 而变(官方文档明确「这张表
//! 不完整」),所以本适配器不预设取值表:读当前值 → 有界切换 → 每步复核
//! 状态栏;转回起点即目标不可达 → 字段级 unsupported。

use kaya_core::agents::runtime_config::{
    ModelTarget, RuntimeConfigField, RuntimeConfigOutcome, RuntimeConfigPatch,
};
use kaya_core::pty::screen::{ScreenBackground, ScreenStyleSpan, StyledRuntimeScreen};

use super::{
    alias_candidates, apply_in_order, classify_session_error, close_picker, has_current_marker,
    is_safe_picker_label, status_matches, token_contains, Driver, FieldError, ProbeModelRow,
    RuntimeAdapter, RuntimeKey, RuntimeSession, RUNTIME_MAX_STEPS,
};

/// 模型及其二级 Default variant 对话框的原生标题。
const MODEL_EVIDENCE: &[&str] = &["Select model", "Select variant"];
/// variant 由行首标题证明；页脚只保留模型自己的 ctrl+f，避免整屏误命中 esc 子串。
const MODEL_FOOTER: &[&str] = &["ctrl+f"];
/// 「当前模型」标记(实测:当前模型行带 `●`)。
const CURRENT_MARKERS: &[&str] = &["●"];

/// OpenCode 适配器。
pub(crate) struct OpencodeAdapter;

impl RuntimeAdapter for OpencodeAdapter {
    fn agent_id(&self) -> &str {
        "opencode"
    }

    fn apply(
        &mut self,
        session: &mut dyn RuntimeSession,
        patch: &RuntimeConfigPatch,
    ) -> Result<RuntimeConfigOutcome, String> {
        Ok(apply_in_order(
            session,
            self.agent_id(),
            patch,
            |drv, field, value| match field {
                RuntimeConfigField::Model => apply_model(drv, value),
                RuntimeConfigField::Thinking => apply_thinking(drv, value),
                RuntimeConfigField::Permission => apply_permission(drv, value),
            },
        ))
    }
}

/// 对话框的**弹层**(模态)范围。
///
/// 弹层由**标题行上覆盖标题文字的那个非默认背景区间**圈定(列区间 +
/// 背景色)。桌面真机帧整屏带显式背景,标题行上会有多段非默认区间,
/// 只有覆盖标题列的那一段是弹层本体。
///
/// 不用文本列号推算:列区间会随终端宽度变,而背景区间是弹层自己的事实。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OpencodeModal {
    /// 标题所在行(屏幕行号)。
    title_row: u16,
    /// 弹层左边界列(含)。
    start_col: u16,
    /// 弹层右边界列(不含)。
    end_col: u16,
    /// 弹层本体背景。
    background: ScreenBackground,
}

/// `/models` 对话框:定位目标行 → 焦点导航 → Enter(仅当前会话)。
///
/// 纪律(逐条对应「模型字段 fail-closed」):
///
/// 1. **目录目标先解析**:别名 → 目录里的 `(provider, model)` 两维目标。
///    解析失败 / 没有目录 → 字段级 `unsupported`,**连 picker 都不开**
///    —— 绝不用「按别名模糊匹配」的旧口径(那会命中**另一个 provider**
///    的同名模型行);
/// 2. **没有样式帧就不提交**:焦点只能靠背景色表达,读不到样式 ⇒
///    零写入;
/// 3. **唯一焦点行**:弹层里必须**恰好一行**带非弹层背景;零行 / 多行 ⇒
///    不提交;
/// 4. **焦点 ≠ 当前模型**:`●` 是当前模型标记,不是焦点;两者分开判;
/// 5. **Enter 只在焦点行 == 目标行时按**,且目标行必须由**完整行锚点**
///    唯一命中。
fn apply_model(drv: &mut Driver, alias: &str) -> Result<(), FieldError> {
    // 目录目标:**开 picker 之前**解析(解析失败 → 零写入)。
    //
    // 错误归类(controller run a533329b6746 实证修正):`model_target` 的
    // 外层错误**不是**数据层结论 —— 读闸竞争 / 采样超时是
    // `runtime_session_unavailable:*`(瞬时,可重试),PTY 消失是
    // instance_changed;只有数据层明确证明目标不可用
    // (`agent_runtime_unsupported`:路由未就绪 / 目录解析失败)才报
    // unsupported。blanket 映射会把瞬时的证据不足写成「不支持」,把生产
    // 缺陷藏起来。
    let target = drv
        .session
        .model_target(alias)
        .map_err(|error| classify_session_error(&error))?;
    let target = target.ok_or_else(FieldError::unsupported)?;
    // 候选标签 = 目录里的**完整行锚点**(自定义显示名 / `provider 名
    // (模型 id)`)—— 裸 model id / slug / 完整别名**不是**候选(它们不带
    // provider 维度,会唯一命中**另一个 provider** 的同名行)。
    let labels = alias_candidates(alias, Some(&target));
    if labels.is_empty() {
        return Err(FieldError::unsupported());
    }
    // **搜索兜底的过滤词** = `target.display`(provider 名 (模型 id))——
    // 它会被原样打进对话框的 `Search` 输入框。provider 名 / 模型 id 是
    // 模型库里的**用户自由文本**(写盘漏斗只 trim,不校验控制字符)——
    // 含换行 / ESC / 不可见双向字符时原样打进去等于给 agent TUI 一个
    // 注入口(换行会把后半截甩进 composer)。与 picker 候选标签同一道
    // 判定(`is_safe_picker_label`):不安全即字段级 unsupported、**零写入**
    // (连 picker 都不开)。
    if !is_safe_picker_label(&target.display) {
        return Err(FieldError::unsupported());
    }
    // 样式帧支持:读不到 ⇒ 这个 picker 的焦点无法证明 ⇒ 零写入。
    let probe = drv
        .session
        .read_styled_screen()
        .map_err(|error| classify_session_error(&error))?;
    let Some(probe) = probe else {
        return Err(FieldError::unsupported());
    };
    if probe.text.trim().is_empty() {
        // **空帧**(vt100 panic 后网格被重置 / pane 还没画东西)⇒ 没有焦点
        // 可言 ⇒ 字段级 unsupported、零写入(不去猜屏上有没有对话框)。
        return Err(FieldError::unsupported());
    }
    // isolated-test 验收标记(Task 6L fix round 1):opencode 的提交路径
    // 不经 `Driver::open_picker`(样式帧逐键),按 codex 直参路径的同款
    // 先例在**首键之前**(全部零键前置闸通过之后)留一次零正文
    // `runtime_open_sequence` 事件 —— 桌面验收用同一套证据口径区分
    // 「原生交互序列真的发生过」与「凭空报 applied」。前置拒写(上面的
    // 目录 / 标签 / 样式帧闸)零按键,不会走到这里,标记恰好一次。
    crate::verify_trace::log_open_sequence();
    // 打开对话框:登记锚点(闭合证明用)+ 逐键读样式帧。
    drv.set_picker_evidence(MODEL_EVIDENCE, MODEL_FOOTER, &[]);
    drv.set_picker_open(true);
    drv.press_styled(RuntimeKey::Text("/models".into()))?;
    let sample = drv.press_styled(RuntimeKey::Enter)?;
    drv.observe_picker_anchors(&sample.text);
    // 定位 + 导航 + 提交。
    focus_target_row(drv, sample, &target, &labels)?;
    let screen = drv.press_styled(RuntimeKey::Enter)?;
    // variants 会让模型提交后继续打开 Default 聚焦的 variant 弹层。
    // 只有完整原生结构证明 Default 是唯一焦点，才允许再按一次 Enter；
    // 否则既不能报模型已生效，也不能让后续字段写进这个弹层。
    if !drv.picker_closed_after_commit(&screen.text) {
        if owned_variant_default_frame(&screen).is_none() {
            return Err(FieldError::verify_failed());
        }
        let screen = drv.press_styled(RuntimeKey::Enter)?;
        if !drv.picker_closed_after_commit(&screen.text) {
            return Err(FieldError::verify_failed());
        }
    }
    verify_model(drv, &target, &labels)
}

/// 弹层 + 焦点行 + 目标行:定位并把焦点落到目标行(**不提交**)。
///
/// 每一步都**重读样式帧**并**重新定位**(画面重绘后行号会变,拿旧行号
/// 导航会按到别的行)。
fn focus_target_row(
    drv: &mut Driver,
    mut sample: StyledRuntimeScreen,
    target: &ModelTarget,
    labels: &[String],
) -> Result<StyledRuntimeScreen, FieldError> {
    // **弹层必须先定位**:定位不到(标题漂移 / 对话框没开 / 空帧 / 形态
    // 未知)⇒ 字段级 unsupported,**一个键都不再发** —— 尤其**不能**把
    // 完整锚点写进一个不知道是什么的输入框(composer)。
    let (mut modal, mut rows, mut search_row) =
        locate_modal(&sample).ok_or_else(FieldError::unsupported)?;
    if target_row(&sample, &rows, labels, search_row).is_none() {
        // 目标不在可见区(列表滚动过)⇒ 用对话框自带的 `Search` 框把它
        // 捞进来。过滤词 = 目录里的**完整行锚点**(带 provider 维度)。
        sample = filter_to_target(drv, target, search_row)?;
        let (next_modal, next_rows, next_search_row) =
            locate_modal(&sample).ok_or_else(FieldError::unsupported)?;
        modal = next_modal;
        rows = next_rows;
        // 搜索框那一行在过滤后**显示的就是过滤词本身** —— 它与目标行
        // 逐字相同,不排除就会「命中两行」→ 误判歧义 → 零提交。弹层布局
        // 固定,搜索框的行号在过滤前后不变,所以沿用过滤前认出的那一行;
        // 认不出(这个版本没有 `Search` 行)⇒ 保守起见不用搜索兜底。
        search_row = search_row.or(next_search_row);
    }
    for _ in 0..RUNTIME_MAX_STEPS {
        let focused = focused_row(&sample, &modal, &rows).ok_or_else(FieldError::unsupported)?;
        let target_row_index =
            target_row(&sample, &rows, labels, search_row).ok_or_else(FieldError::unsupported)?;
        if focused == target_row_index {
            return Ok(sample);
        }
        let key = if focused < target_row_index {
            RuntimeKey::Down
        } else {
            RuntimeKey::Up
        };
        sample = drv.press_styled(key)?;
        let (next_modal, next_rows, _) =
            locate_modal(&sample).ok_or_else(FieldError::unsupported)?;
        modal = next_modal;
        rows = next_rows;
    }
    // 有界步数用尽仍没落到目标行 —— 绝不提交。
    Err(FieldError::verify_failed())
}

/// 在对话框的 `Search` 框里输入目标锚点,把目标行捞进可见区。
///
/// 过滤词是**完整行锚点**(`provider 名 (模型 id)`)—— 生产上 opencode 的
/// 模型显示名就是它(见 `agent_config::opencode_apply` 写入的
/// `models[].name`)。
///
/// **过滤词必须是安全文本**:provider 名 / 模型 id 是模型库里的**用户自由
/// 文本**(写盘漏斗只 trim,不校验控制字符),原样打进输入框等于给 agent TUI
/// 一个注入口 —— 换行会把后半截甩进 composer,ESC 序列能劫持输入行。
/// 与 picker 候选标签同一道判定(`is_safe_picker_label`):不安全即字段级
/// unsupported、**零写入**(一个字都不打)。
fn filter_to_target(
    drv: &mut Driver,
    target: &ModelTarget,
    search_row: Option<u16>,
) -> Result<StyledRuntimeScreen, FieldError> {
    // 认不出搜索框那一行 ⇒ 不敢往「不知道是什么的输入框」里写完整锚点
    // ⇒ 字段级 unsupported(零提交)。
    let Some(search_row) = search_row else {
        return Err(FieldError::unsupported());
    };
    let term = target.display.trim().to_string();
    if term.is_empty() {
        return Err(FieldError::unsupported());
    }
    // **生成 term 之前**的安全闸:不安全文本一个字节都不写(零写入)。
    if !is_safe_picker_label(&term) {
        return Err(FieldError::unsupported());
    }
    let sample = drv.press_styled(RuntimeKey::Text(term.clone()))?;
    // 输入必须**真的落在搜索框里**(那一行现在显示的就是过滤词)——
    // 否则说明键打到了别处(composer / 别的控件),继续下去就是在往
    // 未知的地方写正文 ⇒ 零提交。
    let line = sample
        .text
        .lines()
        .nth(usize::from(search_row))
        .unwrap_or_default();
    if !line.contains(term.as_str()) {
        return Err(FieldError::unsupported());
    }
    Ok(sample)
}

/// 弹层定位:标题行 + 弹层本体区间 + 弹层行集合。
///
/// 标题取**最后一次**渲染(屏上若留着旧渲染,取最早会把区域拉到旧帧)。
/// 弹层本体 = 标题行上**覆盖标题文字列区间**的非默认背景区间,必须恰好
/// 一段(多段 / 没有 ⇒ 形态未知 ⇒ 不认)。整屏显式背景的真机帧上,标题行
/// 还会有屏幕背景的边区间 —— 它们不覆盖标题列,不进判定。
fn locate_modal(sample: &StyledRuntimeScreen) -> Option<(OpencodeModal, Vec<u16>, Option<u16>)> {
    locate_modal_titled(sample, "select model")
}

fn locate_variant_modal(
    sample: &StyledRuntimeScreen,
) -> Option<(OpencodeModal, Vec<u16>, Option<u16>)> {
    locate_modal_titled(sample, "select variant")
}

/// 测试用**:标题行 + 弹层列区间 + 背景**(纯几何,不含正文)。
///
/// 生产路径只经 [`owned_model_picker_frame`] 与字段适配器消费定位结果;
/// 这个入口让单测能直接断言**列号**,把「非 ASCII 前缀下字节数 ≠ 格数」
/// 这类错位锁成回归(见 `agent_runtime::tests` 的网格列用例)。
#[cfg(test)]
pub(crate) fn modal_geometry(
    sample: &StyledRuntimeScreen,
) -> Option<(u16, u16, u16, ScreenBackground)> {
    let (modal, _, _) = locate_modal(sample)?;
    Some((
        modal.title_row,
        modal.start_col,
        modal.end_col,
        modal.background,
    ))
}

/// 标题在**这一行**上的字节区间 `[start, end)`(要求标题紧跟行首空白)。
///
/// 不整串 `to_lowercase()` 再 `find`:lowercase 会改变字符数 / 字节数
/// (`İ` → `i̇`、`K` U+212A → `k`),用它的下标去切原串会错位、甚至切在
/// 字符中间;而弹层标题必须是**逐字命中**的固定标题,不是任意子串命中
/// (放宽会让屏上任何写着 `Select model` 的行都被当成弹层标题)。
fn title_prefix_range(line: &str, title: &str) -> Option<(usize, usize)> {
    let start = line.len() - line.trim_start().len();
    let mut end = start;
    let mut needle = title.chars();
    for (offset, ch) in line.get(start..)?.char_indices() {
        let Some(expected) = needle.next() else { break };
        // `title` 是数据层固定的小写 ASCII;非 ASCII 字符原样比较必然不等
        // ⇒ 该行不是标题行(fail-closed,不做 Unicode case folding)。
        if ch.to_ascii_lowercase() != expected {
            return None;
        }
        end = start + offset + ch.len_utf8();
    }
    // 这一行比标题短(needle 没耗尽)⇒ 不是标题行。
    if needle.next().is_some() {
        return None;
    }
    Some((start, end))
}

/// 反推「`text` 在 `row` 上占到的终止列」:用 renderer 自己的
/// [`StyledRuntimeScreen::text_in_columns`] 逐列试探,返回**最小**的 `c`,
/// 使 `[from_col, c)` 这段终端格逐字渲染出 `text`。
///
/// 为什么不用自己算的宽度:列号是**终端格**——宽字符占两格、组合字符零格
/// (跟随前一格)、半个宽字符不进入区间。这套规则由 renderer 定义一次
/// (`text_in_columns`),这里直接反推就与它逐字一致;按字节下标或字符数
/// 猜格数在非 ASCII 前缀(框线 `│` 3 字节 1 格、CJK 3 字节 2 格)上必然
/// 错位,错位后标题区间会与相邻背景段相交 ⇒ 弹层被判「形态未知」。
fn columns_rendered_by(
    sample: &StyledRuntimeScreen,
    row: u16,
    from_col: u16,
    text: &str,
) -> Option<u16> {
    if text.is_empty() {
        return Some(from_col);
    }
    // 该行样式的最大列 = 屏幕列数(renderer 每行都会补到满宽)。
    let last_col = sample
        .spans
        .iter()
        .filter(|span| span.row == row)
        .map(|span| span.end_col)
        .max()?;
    (from_col..=last_col).find(|column| sample.text_in_columns(row, from_col, *column) == text)
}

fn locate_modal_titled(
    sample: &StyledRuntimeScreen,
    title: &str,
) -> Option<(OpencodeModal, Vec<u16>, Option<u16>)> {
    let lines: Vec<&str> = sample.text.split('\n').collect();
    // 标题行:取**最后一次**渲染。**找不到 ⇒ 弹层没定位**(`None`)——
    // 绝不把「没找到」当成第 0 行(那会让目标行定位落到屏上任意一行,
    // 随后还可能把完整锚点写进**未知**的输入框)。
    let (title_row, start_byte, end_byte) =
        lines.iter().enumerate().rev().find_map(|(row, line)| {
            title_prefix_range(line, title).map(|(start, end)| (row as u16, start, end))
        })?;
    // 弹层本体 = **覆盖标题文字列区间**的那个非默认背景区间。桌面真机帧
    // (controller run ac7d09af171b 实证)与 160 列 harness 帧的关键差异:
    // opencode **整屏带显式背景色**,标题行上除了弹层本体还有左右缘的
    // 屏幕背景区间 —— 旧的「标题行恰好一段非默认背景」会把真机帧判成
    // 「形态未知」⇒ 字段级 unsupported。按标题列区间取覆盖区间后,仍要求
    // 恰好一段(覆盖标题的区间多段 = 形态未知,不认)。
    let line = *lines.get(usize::from(title_row))?;
    // 标题文字的列区间必须按**终端格**算(宽字符两格、组合字符零格),
    // 由 renderer 的 `text_in_columns` 反推(见 `columns_rendered_by`)。
    // 旧实现拿 lowercase 字符串的**字节**下标当列号、又用 `chars().count()`
    // 算长度 —— 非 ASCII 前缀下区间整体右移,一旦右侧还有别的背景段就会
    // 命中两段,把合法帧判成「形态未知」(2026-11-14 #185)。
    let title_start_col = columns_rendered_by(sample, title_row, 0, &line[..start_byte])?;
    let title_end_col = columns_rendered_by(
        sample,
        title_row,
        title_start_col,
        &line[start_byte..end_byte],
    )?;
    let title_cols = (title_start_col, title_end_col);
    let mut body: Vec<&ScreenStyleSpan> = sample
        .spans
        .iter()
        .filter(|span| {
            span.row == title_row
                && span.background != ScreenBackground::Default
                && span.start_col < title_cols.1
                && span.end_col > title_cols.0
        })
        .collect();
    if body.len() != 1 {
        return None;
    }
    let span = body.remove(0);
    let modal = OpencodeModal {
        title_row,
        start_col: span.start_col,
        end_col: span.end_col,
        background: span.background,
    };
    let rows = modal_rows(sample, &modal);
    if rows.is_empty() {
        // 弹层一行都没画出来 ⇒ 没定位。
        return None;
    }
    // 搜索框行(实测:标题下面那行写着 `Search`)。过滤之后它显示的是过滤词
    // 本身 —— 目标行定位必须排除它,否则会「命中两行」。
    let search_row = lines
        .iter()
        .enumerate()
        .find(|(_, line)| line.trim().eq_ignore_ascii_case("search"))
        .map(|(index, _)| index as u16);
    Some((modal, rows, search_row))
}

/// 弹层绘制的行(从标题行往下连续的一段)。
///
/// 一行属于弹层 = 该行在弹层列区间上带**弹层本体背景**。真机焦点行保留
/// 本体背景的侧 padding(实测形态 233 / 216 / 233),所以按本体背景取行
/// 不会丢焦点行;同时弹层底界之外是屏幕背景(桌面真机帧**整屏显式背景**,
/// controller run ac7d09af171b 实证)——「任何非默认背景」的旧判定会把
/// 弹层下方的屏幕背景行一路收进弹层,把焦点判定污染成多命中。
fn modal_rows(sample: &StyledRuntimeScreen, modal: &OpencodeModal) -> Vec<u16> {
    let mut rows = Vec::new();
    let mut row = modal.title_row;
    while row < u16::MAX {
        let drawn = sample.spans.iter().any(|span| {
            span.row == row
                && span.background == modal.background
                && span.start_col < modal.end_col
                && span.end_col > modal.start_col
        });
        if !drawn {
            break;
        }
        rows.push(row);
        row += 1;
    }
    rows
}

/// 一行在弹层列区间内的**背景集合**(去重)。
fn row_backgrounds(
    spans: &[ScreenStyleSpan],
    row: u16,
    start_col: u16,
    end_col: u16,
) -> Vec<ScreenBackground> {
    let mut out: Vec<ScreenBackground> = Vec::new();
    for span in spans.iter().filter(|span| span.row == row) {
        if span.start_col < end_col && span.end_col > start_col && !out.contains(&span.background) {
            out.push(span.background);
        }
    }
    out
}

/// 弹层里**唯一**带非弹层背景的行(= 焦点行)。
///
/// 零行(焦点在可见区之外 / 形态未知)或多行(焦点样式不唯一)⇒ `None`
/// ⇒ 不提交。
fn focused_row(sample: &StyledRuntimeScreen, modal: &OpencodeModal, rows: &[u16]) -> Option<u16> {
    let mut hits: Vec<u16> = Vec::new();
    for row in rows {
        let backgrounds = row_backgrounds(&sample.spans, *row, modal.start_col, modal.end_col);
        if backgrounds
            .iter()
            .any(|background| *background != modal.background)
        {
            hits.push(*row);
        }
    }
    if hits.len() == 1 {
        Some(hits[0])
    } else {
        None
    }
}

/// 模型提交后的二级 variant 选择器，仅承认 Default 的唯一焦点。
fn owned_variant_default_frame(sample: &StyledRuntimeScreen) -> Option<(OpencodeModal, u16)> {
    let (modal, _rows, _) = locate_variant_modal(sample)?;
    let text = |row| sample.text_in_columns(row, modal.start_col, modal.end_col);
    if text(modal.title_row).split_whitespace().collect::<Vec<_>>() != ["Select", "variant", "esc"]
    {
        return None;
    }
    let search_row = modal.title_row.checked_add(2)?;
    let default_row = modal.title_row.checked_add(4)?;
    if text(search_row).trim() != "Search" || text(default_row).trim() != "Default" {
        return None;
    }
    let options = kaya_core::agents::runtime_config::runtime_field_options("opencode")?;
    let mut option_rows = Vec::new();
    let mut row = default_row;
    loop {
        let value = text(row).trim().to_lowercase();
        if value != "default" && !options.thinking.contains(&value.as_str()) {
            break;
        }
        option_rows.push(row);
        row = row.checked_add(1)?;
    }
    let focus = focused_row(sample, &modal, &option_rows)?;
    if focus != default_row {
        return None;
    }
    let last_row = *option_rows.last()?;
    if (modal.title_row..=last_row).all(|row| {
        let mut col = modal.start_col;
        for span in sample.spans.iter().filter(|span| {
            span.row == row && span.start_col < modal.end_col && span.end_col > modal.start_col
        }) {
            if span.start_col != col
                || span.end_col > modal.end_col
                || span.background == ScreenBackground::Default
                || (row != focus && span.background != modal.background)
            {
                return false;
            }
            col = span.end_col;
        }
        col == modal.end_col
    }) {
        Some((modal, default_row))
    } else {
        None
    }
}

/// 持域输入阶段承认完整模型弹层或其 Default variant 后续弹层。
pub(crate) fn owned_model_picker_frame(sample: &StyledRuntimeScreen) -> bool {
    if owned_variant_default_frame(sample).is_some() {
        return true;
    }
    let Some((modal, rows, _)) = locate_modal(sample) else {
        return false;
    };
    let text = |row| sample.text_in_columns(row, modal.start_col, modal.end_col);
    if text(modal.title_row).split_whitespace().collect::<Vec<_>>() != ["Select", "model", "esc"] {
        return false;
    }
    let Some(footer) = rows.iter().copied().find(|row| {
        text(*row).split_whitespace().collect::<Vec<_>>()
            == ["Connect", "provider", "ctrl+a", "Favorite", "ctrl+f"]
    }) else {
        return false;
    };
    let Some(focus) = focused_row(sample, &modal, &rows) else {
        return false;
    };
    // 标题、间隔、Search 固定占四行；搜索词变化后也不能把搜索框当选项。
    if focus < modal.title_row.saturating_add(4)
        || focus >= footer
        || text(focus).trim().trim_start_matches('●').trim().is_empty()
    {
        return false;
    }
    // 从标题到页脚必须是完整、连续的同列矩形，不能拿一小段背景充当弹层。
    (modal.title_row..=footer).all(|row| {
        let mut col = modal.start_col;
        for span in sample.spans.iter().filter(|span| {
            span.row == row && span.start_col < modal.end_col && span.end_col > modal.start_col
        }) {
            if span.start_col != col
                || span.end_col > modal.end_col
                || span.background == ScreenBackground::Default
                || (row != focus && span.background != modal.background)
            {
                return false;
            }
            col = span.end_col;
        }
        col == modal.end_col
    })
}

/// 目标行:完整行锚点在弹层里**唯一**命中的那一行。
///
/// 命中零行(不在可见区)或多行(不唯一)⇒ `None`。
fn target_row(
    sample: &StyledRuntimeScreen,
    rows: &[u16],
    labels: &[String],
    exclude_row: Option<u16>,
) -> Option<u16> {
    let lines: Vec<&str> = sample.text.split('\n').collect();
    let mut hits: Vec<u16> = Vec::new();
    for row in rows {
        // 搜索框那一行显示的是**过滤词本身**,与目标行逐字相同 ——
        // 它不是模型行,必须排除(否则「命中两行」= 误判歧义)。
        if exclude_row == Some(*row) {
            continue;
        }
        let Some(line) = lines.get(usize::from(*row)) else {
            continue;
        };
        if labels.iter().any(|label| token_contains(line, label)) {
            hits.push(*row);
        }
    }
    if hits.len() == 1 {
        Some(hits[0])
    } else {
        None
    }
}

/// 模型核验:优先**新鲜状态栏**,不足时**重开对话框**读当前项标记。
///
/// 两条路都必须是**无歧义**的:
///
/// - 状态栏的 model 段 = `<模型显示名> <provider 名>`(实测),生产上
///   模型显示名就是**目录里的完整行锚点** —— 锚点必须逐字出现在 model
///   段的**开头**(后面只允许跟一个空格分隔的 provider 名);
/// - 对话框兜底读**目标行的当前标记**(`●`)—— 行级证据,与显示名无关。
///
/// 命令回显与历史 transcript **都不算证据**。
fn verify_model(
    drv: &mut Driver,
    target: &ModelTarget,
    labels: &[String],
) -> Result<(), FieldError> {
    if verify_model_by_status(drv, target).is_ok() {
        return Ok(());
    }
    verify_model_by_picker(drv, labels)
}

/// 新鲜状态栏核验:model 段必须以**完整行锚点**开头。
fn verify_model_by_status(drv: &mut Driver, target: &ModelTarget) -> Result<(), FieldError> {
    let observed = drv
        .verified_status()?
        .model
        .ok_or_else(FieldError::verify_failed)?;
    let anchor = target.display.trim();
    if anchor.is_empty() {
        return Err(FieldError::verify_failed());
    }
    if observed == anchor || observed.starts_with(&format!("{anchor} ")) {
        Ok(())
    } else {
        Err(FieldError::verify_failed())
    }
}

/// 对话框兜底:重开 `/models`,读**目标行**的当前标记(`●`),再证明对话框
/// 关了。
///
/// **新鲜性**:目标行必须**没在**打开对话框之前那一屏里逐字出现过 ——
/// 否则读到的是上一次渲染的旧行,不是本次新产生的当前项。
fn verify_model_by_picker(drv: &mut Driver, labels: &[String]) -> Result<(), FieldError> {
    // 基线:打开核验对话框**之前**的屏幕(新鲜性判定用)。
    let baseline = drv
        .session
        .read_screen()
        .map_err(|error| classify_session_error(&error))?;
    let baseline_lines: Vec<&str> = baseline.lines().map(str::trim).collect();
    // 重开的核验对话框**必须登记**(2026-11-06,Task 8):它同样是一个
    // 可能留在屏上的模态弹层 —— 关不掉时必须由字段收尾的清理负责
    // (Escape + 证明关闭),不能留一个没人管的弹层给后面的字段(它们会把
    // 正文打进那个弹层里)。登记后 `apply_in_order` 会在收尾时接管它。
    drv.set_picker_open(true);
    drv.press_styled(RuntimeKey::Text("/models".into()))?;
    let sample = drv.press_styled(RuntimeKey::Enter)?;
    let (_modal, rows, search_row) = locate_modal(&sample).ok_or_else(FieldError::verify_failed)?;
    let row =
        target_row(&sample, &rows, labels, search_row).ok_or_else(FieldError::verify_failed)?;
    let line = sample
        .text
        .lines()
        .nth(usize::from(row))
        .unwrap_or_default();
    let marked = has_current_marker(line, CURRENT_MARKERS);
    // 关掉重开的对话框,并**证明**它真的关了(证明不了 → 字段失败,
    // 由收尾清理兜底,不许留一个没人管的对话框)。
    let screen = drv.press_styled(RuntimeKey::Escape)?;
    if !drv.picker_closed_after_commit(&screen.text) {
        return Err(FieldError::verify_failed());
    }
    // 新鲜性:目标行逐字出现在基线里 → 旧渲染,不算证据。
    if baseline_lines.contains(&line.trim()) {
        return Err(FieldError::verify_failed());
    }
    if marked {
        Ok(())
    } else {
        Err(FieldError::verify_failed())
    }
}

/// `ctrl+t` 循环变体:读当前变体 → 有界切换 → 每步复核状态栏。
///
/// 尚未选择 variant 时，只有当前模型的有效集合可核验才允许首次按键；
/// 写入与读取两侧显式按字典序排列，首项据此预判并立即核验；
/// 集合不明或目标不在集合内都零写入，瞬时读取失败仍可重试。
///
/// 原生环含「未选」档(2026-11-12 真机字节证据):末项再按一次是取消
/// 选择(读回 None),未选再按才进首项。循环接受取消选择步的两道复核:
/// 状态栏结构性解析成功 + 当前 variant 重新核算确为有效集合末项;
/// 任何其它 None 一律 verify_failed,绝不把 None 当任何档位。
///
/// isolated-test 验收标记(Task 6M):Ctrl+T 循环是真实的原生交互序列
/// (不开 picker),按 codex 直参 / claude Shift+Tab 的同款先例,在全部
/// 零键前置闸(状态栏身份 / 有效集合 / 目标在集合内)通过之后、首键之前
/// 留一次零正文 `runtime_open_sequence` 标记;已是目标 / 闭集外拒写零按
/// 键,标记恰好零次(标记只证明交互**尝试**,不证明 applied)。
fn apply_thinking(drv: &mut Driver, target: &str) -> Result<(), FieldError> {
    let status = drv.verified_status()?;
    let mut marked = false;
    let current = match status.thinking {
        Some(current) => current,
        None => {
            let mut efforts = drv
                .session
                .thinking_efforts(status.model.as_deref())
                .map_err(|error| classify_session_error(&error))?
                .ok_or_else(FieldError::verify_failed)?;
            // OpenCode 1.19.5 按 variants 对象的序列化顺序循环；serde_json
            // 的对象键顺序与这里的排序一致，首项不能按共享词表猜测。
            efforts.sort();
            efforts.dedup();
            let Some(first) = efforts.first().cloned() else {
                return Err(FieldError::unsupported());
            };
            if !efforts.iter().any(|effort| effort == target) {
                return Err(FieldError::unsupported());
            }
            crate::verify_trace::log_open_sequence();
            marked = true;
            drv.press(RuntimeKey::Ctrl('t'))?;
            let observed = drv
                .verified_status()?
                .thinking
                .ok_or_else(FieldError::verify_failed)?;
            if observed != first {
                return Err(FieldError::verify_failed());
            }
            observed
        }
    };
    if status_matches(&current, target) {
        return Ok(());
    }
    if !marked {
        // 已选 variant 的循环路径:零键前置闸(状态栏身份)已通过,
        // 首键之前留同一条序列的唯一标记。
        crate::verify_trace::log_open_sequence();
    }
    // 真机环(run 1f7f006df641 pane A 字节证据,2026-11-12):Ctrl+T 从
    // 有效集合**末项**再按一次是**取消选择**(状态栏 variant 段被空格
    // 擦除、整行重绘,thinking 读回 None),不是转回首项;从「未选」再
    // 按才进首项。取消选择步只在接受两道复核后成立:①状态栏结构性
    // 解析成功(verified_status Ok —— 模型完整锚点 / 权限段 / 结构锚
    // 全部在场,身份与预算闸原样);②当前 variant 经 thinking_efforts
    // 重新核算确为有效集合末项。任何其它 None 一律 verify_failed,
    // 绝不把 None 当任何档位;同一字段周期至多一次取消选择。
    let mut saw_deselect = false;
    for _ in 0..RUNTIME_MAX_STEPS {
        drv.press(RuntimeKey::Ctrl('t'))?;
        let status = drv.verified_status()?;
        let observed = match status.thinking {
            Some(observed) => observed,
            None => {
                if saw_deselect {
                    return Err(FieldError::verify_failed());
                }
                let mut efforts = drv
                    .session
                    .thinking_efforts(status.model.as_deref())
                    .map_err(|error| classify_session_error(&error))?
                    .ok_or_else(FieldError::verify_failed)?;
                efforts.sort();
                efforts.dedup();
                match efforts.last() {
                    Some(last) if status_matches(last, &current) => {
                        saw_deselect = true;
                        continue;
                    }
                    _ => return Err(FieldError::verify_failed()),
                }
            }
        };
        if status_matches(&observed, target) {
            return Ok(());
        }
        if status_matches(&observed, &current) {
            // 转回起点:目标变体不在本模型的变体列表里。
            return Err(FieldError::unsupported());
        }
    }
    Err(FieldError::verify_failed())
}

/// `tab` / `shift+tab` 在 Build / Plan 之间切换:读当前模式 → 有界切换。
///
/// 当前模式读不到 → 不盲按。
///
/// isolated-test 验收标记(Task 6M):Tab 循环是真实的原生交互序列(不开
/// picker),在零键前置闸(状态栏身份 / 当前模式可读)通过之后、首键之前
/// 留一次零正文 `runtime_open_sequence` 标记;已是目标 / 模式未知零按键,
/// 标记恰好零次(标记只证明交互**尝试**,不证明 applied)。
fn apply_permission(drv: &mut Driver, target: &str) -> Result<(), FieldError> {
    let status = drv.verified_status()?;
    let current = status.permission.ok_or_else(FieldError::verify_failed)?;
    if status_matches(&current, target) {
        return Ok(());
    }
    crate::verify_trace::log_open_sequence();
    for _ in 0..RUNTIME_MAX_STEPS {
        drv.press(RuntimeKey::Tab)?;
        let status = drv.verified_status()?;
        let observed = status.permission.ok_or_else(FieldError::verify_failed)?;
        if status_matches(&observed, target) {
            return Ok(());
        }
        if status_matches(&observed, &current) {
            // 转回起点:目标模式不在可切换的 agent 列表里。
            return Err(FieldError::unsupported());
        }
    }
    Err(FieldError::verify_failed())
}

// ─── Task 6L:model 只读原生探测(桌面验收的状态栏兜底证据) ──────────────
//
// OpenCode 状态栏**有**模型段(完整行锚点形态)—— 桌面验收的基线优先取
// 生产 watcher 的新鲜状态栏;状态栏读不到(窄终端紧凑布局 / 首页视图
// 状态行不在尾部窗口,catalog status_patterns 已登记的缺口)时调用方
// 回落本探测,证据口径与字段核验的 [`verify_model_by_picker`] 同款:
// `●` 是「当前模型」标记(**不是焦点**),反查探测行得到别名。

/// OpenCode 字段的只读原生探测(Task 6L;窄闭集只有 model)。
///
/// 只读交互:只发 `/models` 正文 + Enter + Escape —— 不导航(方向键会
/// 移动焦点)、不按提交 Enter(那会把焦点行提交掉,改变会话状态)。
/// picker 必须被证明关掉;关不掉 → 收尾兜底再关一次 → 仍失败 →
/// cleanup_failed(绝不把「对话框还开着」报成探测成功)。
pub(crate) fn probe_session_field(
    session: &mut dyn RuntimeSession,
    field: RuntimeConfigField,
    model_rows: &[ProbeModelRow],
) -> Result<String, FieldError> {
    let field_name: &'static str = match field {
        RuntimeConfigField::Model => "model",
        RuntimeConfigField::Thinking => "thinking",
        RuntimeConfigField::Permission => "permission",
    };
    crate::verify_trace::log_native_probe(field_name);
    let mut drv = Driver::new(session, "opencode");
    drv.begin_field(1);
    let result = match field {
        RuntimeConfigField::Model => probe_current_model(&mut drv, model_rows),
        // 闭集由命令壳把守(`validate_native_field_probe`);这里是双保险。
        _ => Err(FieldError::unsupported()),
    };
    // 收尾纪律(与 apply_in_order 同款):picker 必须已经被证明关掉 ——
    // 错误路径这里兜底关一次;关不掉 → cleanup_failed。
    if drv.picker_open() && !close_picker(&mut drv) {
        return Err(FieldError::cleanup_failed());
    }
    result
}

/// 开对话框 → 读 `●` 行反查别名 → Escape 并证明关闭。
fn probe_current_model(
    drv: &mut Driver,
    model_rows: &[ProbeModelRow],
) -> Result<String, FieldError> {
    // 与 apply 的 open 序列同款(只读:不导航、不提交)。
    let screen = drv.open_picker(
        &[RuntimeKey::Text("/models".into()), RuntimeKey::Enter],
        MODEL_EVIDENCE,
        MODEL_FOOTER,
        &[],
        false,
        None,
    )?;
    drv.observe_picker_anchors(&screen);
    let resolved = resolve_current_model(drv, model_rows);
    // 关掉对话框并**证明**它真的关了(证明不了 → 字段失败,由收尾
    // 清理兜底,不许留一个没人管的对话框)。
    let closed = match drv.press(RuntimeKey::Escape) {
        Ok(screen) => drv.picker_closed_after_commit(&screen),
        Err(_) => false,
    };
    if !closed {
        return Err(FieldError::verify_failed());
    }
    resolved
}

/// 弹层里「当前模型行」(`●`)→ 探测行别名。
///
/// - 弹层定位需要**样式帧**(标题行的背景区间圈定弹层)—— 读不到 ⇒
///   当前行无法从画面结构里圈出来 ⇒ 字段级 unsupported、零按键;
/// - `●` 行必须**恰好一行**(零行 = 这个版本不渲染当前标记;多行 = 歧义
///   画面)→ verify_failed,不猜;
/// - 反查用与 `target_row` 同款的 `token_contains` 口径;命中零个探测行 →
///   固定 `"unknown"`(读到真实值但不在目录闭集,与 claude / codex 探测
///   同款语义);命中多个 → verify_failed(歧义不猜)。
fn resolve_current_model(
    drv: &mut Driver,
    model_rows: &[ProbeModelRow],
) -> Result<String, FieldError> {
    let sample = drv
        .session
        .read_styled_screen()
        .map_err(|error| classify_session_error(&error))?
        .ok_or_else(FieldError::unsupported)?;
    let (_modal, rows, _search_row) = locate_modal(&sample).ok_or_else(FieldError::unsupported)?;
    let lines: Vec<&str> = sample.text.split('\n').collect();
    let mut marked: Vec<u16> = Vec::new();
    for row in &rows {
        let line = lines.get(usize::from(*row)).copied().unwrap_or_default();
        if has_current_marker(line, CURRENT_MARKERS) {
            marked.push(*row);
        }
    }
    if marked.len() != 1 {
        return Err(FieldError::verify_failed());
    }
    let line = lines
        .get(usize::from(marked[0]))
        .copied()
        .unwrap_or_default();
    let mut hits = model_rows
        .iter()
        .filter(|row| row.labels.iter().any(|label| token_contains(line, label)));
    let Some(row) = hits.next() else {
        return Ok("unknown".to_string());
    };
    if hits.next().is_some() {
        return Err(FieldError::verify_failed());
    }
    Ok(row.alias.clone())
}
