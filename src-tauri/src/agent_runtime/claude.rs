//! Claude Code 原生运行时适配器(2026-10-29,spec §6.3)。
//!
//! 实测依据(本机 Claude Code v2.1.306 / v2.1.312,PTY 只读复验,未发送
//! 模型回合):
//!
//! - `/model` picker:行首 `❯` 标记焦点行;**当前模型行带 `✔`**;
//!   页脚 `Enter to set as default · s to use this session only · Esc to cancel`
//!   —— 所以模型切换**只用 `s`**(`Enter` 会把选择写成「新会话默认模型」,
//!   那是全局配置,不是实例级控制);
//! - `/effort` slider:刻度行上方 `▲` 指示当前档位,档位名在下一行;
//!   页脚 `←/→ to adjust · Enter to confirm · s for this session only · Esc to cancel`
//!   —— 同样只用 `s`;
//! - Permission 模式用 Shift+Tab 循环,状态栏 `⏵⏵ <mode> mode` 是唯一
//!   可靠的当前模式来源 —— 当前模式未知时**不盲按**。
//!
//! 不用 `/model <name>` / `/effort <level>` 直参形式:那两条命令会把选择
//! 写成新会话默认值(spec §4.1 明令禁止)。
//!
//! 区域证据(CRITICAL 2):picker 的原生标题 `Select model` 与页脚
//! `Esc to cancel` 是**首选**证据 —— 标题栏里也写着当前模型名、输入框那
//! 行还带 `❯`(composer 提示符),没有标题就绝不退回整屏匹配。
//!
//! 2026-11-17(run d8ffe8e7c2b1 / 753a3ab7f158 / 验收 run 6e4af44ed0df):
//! 20 模型时弹层高于终端,标题被挤出屏幕(footer / 行仍在)。此时只接受
//! **严格逻辑行**的页脚区域:
//! 页脚是单行或**相邻两行**(`set as default` + `Esc to cancel`),页脚之上
//! 只跳过已证明的 picker chrome(`… +N models` 与 `←/→ to adjust`),列表
//! 必须按**编号行 + 折行续行**解析成逻辑行(续行缩进到该选项的描述列),
//! 区域内**恰好一个**焦点行;任一不满足就 fail-closed。目标匹配只按逻辑行
//! 标签与目录**完整锚点**做规范化后的**逐字等值**(不模糊包含、不跨选项
//! 拼接;折行截断的 `…` 永不命中)。目标 / 当前行不在首屏时用**有界** ↓/↑
//! 滚动(每步都过 `press` 的身份 / 帧闸 / 字段预算)把它带进可见区;提交键
//! 仍是 session-only `s`,关闭证明与 `✔` 语义不变。
//!
//! **诊断读法**(2026-11-17):共享 `open_picker` 的 tail token 仍按**标题**
//! 发现区域 —— 标题被挤出时它会先打 `picker_tail_title_missing` +
//! `driver_picker_region_not_found`,随后本文件的页脚回退**可能成功**。
//! 因此这些 token 只说明「共享区域发现失败」,字段成败要看最终的
//! `runtime_apply_field` / probe 结果,不能把 tail token 单独当成失败结论。
//!
//! 2026-11-17(run 753a3ab7f158):tail 组合是 `body_consumed` +
//! `title_missing` + `footer_present` + `anchors_present`、零提交,但页脚
//! 回退仍拒绝 —— 现有 token 分不清是**模型专属页脚缺失**、**连续锚点块为空
//! / 被非锚行阻断**,还是**焦点数量不是 1**。回退拒绝时按**固定判定顺序**
//! (页脚 → 锚点块 → 焦点)补一组 Claude 局部、固定词表的零正文 token
//! (isolated-test 的 `runtime_driver_gate` 出口):
//! `claude_model_region_footer_missing` / `_footer_split`、
//! `claude_model_region_anchors_missing` / `_anchors_blocked`、
//! `claude_model_region_focus_missing` / `_focus_ambiguous`。现在
//! `footer_split` 表示**折行页脚被接受**(验收 run 的 53 列窄帧走过这条
//! 分支),其余短码仍只描述拒绝结构;都不输出行内容或计数,也不改变写入
//! 或关闭行为。

use kaya_core::agents::runtime_config::{
    ModelTarget, RuntimeConfigField, RuntimeConfigOutcome, RuntimeConfigPatch,
};

use super::{
    alias_candidates, apply_in_order, classify_session_error, close_picker, discover_region,
    status_matches, token_spans, Driver, FieldError, ListStepPhase, PickerRegion, PickerSpec,
    ProbeModelRow, RuntimeAdapter, RuntimeKey, RuntimeSession, RUNTIME_LIST_MAX_STEPS,
    RUNTIME_MAX_STEPS,
};

/// 实测焦点标记(`/model` picker 行首 `❯`)。
const FOCUS_MARKERS: &[&str] = &["❯"];
/// 实测「当前模型」标记(`/model` picker 里当前模型行带 `✔`)。
const CURRENT_MARKERS: &[char] = &['✔'];
/// 实测 picker 标题(区域发现的证据)。
const MODEL_EVIDENCE: &[&str] = &["Select model"];
/// 实测页脚(区域的下界)。
const FOOTER: &[&str] = &["Esc to cancel"];
/// `/model` 页脚的**模型专属**片段:`/effort` 的页脚是
/// `Enter to confirm · … · Esc to cancel`,没有这一段。标题被 20 模型
/// 挤出屏幕时,靠它把「同一个模型 picker」与其它弹层区分开。
const MODEL_FOOTER_PROOF: &str = "set as default";
/// `/effort` slider 的标题(区域发现的证据)。
const EFFORT_EVIDENCE: &[&str] = &["Effort"];
/// `/effort` slider 上可能出现的档位(用于认档位行)。
const EFFORT_LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max", "auto"];
/// Permission 探测的闭集(数据层 `runtime_field_options.json` 的同一来源;
/// 状态栏读到的真实值归一后不在闭集里 → 固定 `"unknown"` token)。
const PERMISSION_LEVELS: &[&str] = &["manual", "accept edits", "plan", "auto"];

/// Claude Code 适配器。
pub(crate) struct ClaudeAdapter;

impl RuntimeAdapter for ClaudeAdapter {
    fn agent_id(&self) -> &str {
        "claude-code"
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
                RuntimeConfigField::Thinking => apply_effort(drv, value),
                RuntimeConfigField::Permission => apply_permission(drv, value),
            },
        ))
    }
}

/// `/model` picker 的执行计划(数据层)。
///
/// `target` = 别名解析回的目录目标(2026-10-30 最终评审 IMPORTANT 2):
/// 别名 ≠ 模型 id(slug 可能带冲突后缀、模型 id 可能跨 provider 重名),
/// 候选标签**只有目录里的完整行锚点**(自定义显示名 /「provider 名
/// (模型 id)」)—— 裸 model id / slug / 完整别名**不能**当候选:它们不带
/// provider 维度,会唯一命中**另一个 provider** 的同名模型行。
fn model_spec(alias: &str, target: Option<&ModelTarget>) -> PickerSpec {
    PickerSpec {
        // Claude 的 picker 在实测宽度下页脚完整;不 opt-in「页脚缺失 → 分隔线」
        // 这条新语义(独立审查 I4)。
        separator_when_footer_missing: false,
        open: vec![RuntimeKey::Text("/model".into()), RuntimeKey::Enter],
        // session-only:Enter = 写成新会话默认模型(全局副作用),绝不用。
        commit: RuntimeKey::Char('s'),
        labels: alias_candidates(alias, target),
        // 「Default (recommended)」那行说明里带着网关别名,但它指「新会话
        // 默认模型」而不是某个模型的身份行 —— 定位时排除。
        exclude: vec!["default"],
        focus_markers: FOCUS_MARKERS.to_vec(),
        evidence: MODEL_EVIDENCE,
        footer: FOOTER,
        // Claude 的 composer 提示符也是 `❯` → 整屏查焦点标记会误判 →
        // 这家只用页脚做独立证据。
        close_markers: Vec::new(),
        filterable: false,
        // Claude 的 `/model` 直接开原生弹层,没有「/ 命令菜单」这一层。
        command_menu: None,
    }
}

/// 模型 picker 的区域:**标题 evidence 优先**;20 模型把标题挤出屏幕时,
/// 退到**严格页脚底部锚定**区域(见 [`footer_anchored_model_region`])。
fn model_region(screen: &str) -> Option<PickerRegion> {
    discover_region(screen, MODEL_EVIDENCE, FOOTER, false)
        .or_else(|| footer_anchored_model_region(screen))
}

/// 标题不可见时的模型区域(**严格逻辑行解析**)。
///
/// 真实 53 列帧(2026-11-17 run 753a3ab7f158)的结构:
///
/// ```text
///   1.  Default (recommended)      Use the default
///                                  model (currently
///                                  kaya/live-a[1m])
/// ❯ 2.  isolated mock (live-a) ✔   Custom model ·
///                                  configured by
///                                  kaya
///   3.  isolated mock (live-b)     Custom model ·
/// …
///      … +N models
/// (blank)
///   ◐ Medium effort ←/→ to adjust
/// (blank)
///   Enter to set as default · s to use this session
///   only · Esc to cancel
/// ```
///
/// 四条同时成立才返回:
///
/// 1. **模型专属页脚**:同一行含 `set as default` 与 `Esc to cancel`,或两段
///    证明落在**相邻两行**(窄终端折行);
/// 2. 页脚之上只跳过**已证明的 picker chrome** —— 严格顺序的一段
///    `(blank, ←/→ to adjust 行, blank)` 与可选的 `… +N models` 汇总行;
///    其它任何未知行都截断区域(不把用户正文 / 对话算进来);
/// 3. 剩余部分是**连续的编号选项块**(`N.` 列 + 折行续行),续行必须缩进到
///    该选项自己的描述列;空行只允许一个且必须夹在同一选项的续行之间;
/// 4. 选项里**恰好一个**焦点行(`❯` 在行首)。
///
/// 只用于**发现区域**;目标定位 / `✔` 读取 / 焦点导航走同一份逻辑行解析
/// ([`parse_model_options`]),提交仍是 session-only `s`,关闭证明不变。
pub(super) fn footer_anchored_model_region(screen: &str) -> Option<PickerRegion> {
    let lines: Vec<&str> = screen.lines().collect();
    let Some((footer_top, split)) = model_footer_top(&lines) else {
        // 零正文诊断:页脚真的不存在。不输出任何行内容或计数。
        crate::verify_trace::log_driver_gate("claude_model_region_footer_missing");
        return None;
    };
    if split {
        // 识别到折行页脚就留固定短码(在锚点 / 焦点检查**之前**;后续仍可能
        // 拒绝)。现场能区分「宽终端单行页脚」与「窄终端折行页脚」。零正文。
        crate::verify_trace::log_driver_gate("claude_model_region_footer_split");
    }
    // 页脚之上已证明的 chrome(严格顺序;未知行不跳)。
    let mut end = footer_top;
    if end >= 3
        && lines[end - 1].trim().is_empty()
        && is_effort_chrome(lines[end - 2])
        && lines[end - 3].trim().is_empty()
    {
        end -= 3;
    }
    if end >= 1 && is_summary_chrome(lines[end - 1]) {
        end -= 1;
    }
    let Some(start) = option_block_start(&lines, end) else {
        // 细分:紧邻行是**非空的非锚点行**(未知 chrome / 折行描述末行)
        // 还是空行(布局密度)。只做布尔判定,不输出行内容。
        if end > 0 && !lines[end - 1].trim().is_empty() {
            crate::verify_trace::log_driver_gate("claude_model_region_anchors_blocked");
        }
        crate::verify_trace::log_driver_gate("claude_model_region_anchors_missing");
        return None;
    };
    let region = PickerRegion { start, end };
    let options = parse_model_options(screen, region);
    let focused = options.iter().filter(|option| option.focused).count();
    if focused != 1 {
        crate::verify_trace::log_driver_gate(if focused == 0 {
            "claude_model_region_focus_missing"
        } else {
            "claude_model_region_focus_ambiguous"
        });
        return None;
    }
    Some(region)
}

/// 页脚顶部行号 + 是否折行(两段证明不在同一行)。
fn model_footer_top(lines: &[&str]) -> Option<(usize, bool)> {
    let single = lines.iter().rposition(|line| {
        let lower = line.to_lowercase();
        lower.contains(MODEL_FOOTER_PROOF) && lower.contains("esc to cancel")
    });
    if let Some(index) = single {
        return Some((index, false));
    }
    let mut split = None;
    for index in 0..lines.len().saturating_sub(1) {
        let head = lines[index].to_lowercase();
        let tail = lines[index + 1].to_lowercase();
        if head.contains(MODEL_FOOTER_PROOF) && tail.contains("esc to cancel") {
            split = Some((index, true));
        }
    }
    split
}

/// 已证明的 picker chrome:`◐ Medium effort ←/→ to adjust`。
fn is_effort_chrome(line: &str) -> bool {
    let lower = line.to_lowercase();
    lower.contains("effort") && lower.contains("←/→ to adjust")
}

/// 已证明的 picker chrome:滚动汇总行 `… +N models`。
fn is_summary_chrome(line: &str) -> bool {
    summary_hidden_count(line).is_some()
}

/// 汇总行 `… +N models` 的**精确**形态解析(`…`,可选空格,`+`,数字,
/// 可选空格,`models`,行尾)。只认这条已证明的 chrome 形状 —— 不要把
/// 任意含 `…` / `+` / `models` 的 transcript 行当成汇总。
pub(super) fn summary_hidden_count(line: &str) -> Option<usize> {
    let trimmed = line.trim();
    let rest = trimmed.strip_prefix('…')?.trim_start();
    let rest = rest.strip_prefix('+')?.trim_start();
    let digits_len = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits_len == 0 {
        return None;
    }
    let (digits, tail) = rest.split_at(digits_len);
    let count: usize = digits.parse().ok()?;
    // 真实 TUI:1 个隐藏行是 `… +1 model`(单数),多个是 `… +N models`
    // (run 805238c44b7c 的 `/model` 帧实证)。数量与词形必须匹配;其它
    // 形态(`+16 model` / `+1 models` 等)一律不认。
    let word = tail.trim();
    if (count == 1 && word != "model") || (count > 1 && word != "models") {
        return None;
    }
    Some(count)
}

/// **可证**的列表总行数:汇总行必须**紧跟在最后一个编号选项之后**
/// (`last + 1`),不看整屏 —— 更上方的 transcript 行即使长得像汇总也不
/// 参与。没有这样的行 → `None`(不猜总数,方向策略回退到「先上」)。
pub(super) fn summary_row_count(screen: &str, options: &[ModelOption]) -> Option<usize> {
    let last_option = options.iter().max_by_key(|option| option.first)?;
    let hidden = summary_hidden_count(screen.lines().nth(last_option.last + 1)?)?;
    let total = last_option.number.checked_add(hidden)?;
    (total > last_option.number).then_some(total)
}

/// 从区域下界向上找到**连续编号选项块**的起点;遇到未知行立刻停。
///
/// 先定位**最近的一条编号起始行**,再校验它与下界之间全是该选项的折行
/// 续行 / 一个空行;否则整块拒绝(不猜)。
fn option_block_start(lines: &[&str], end: usize) -> Option<usize> {
    let mut located = None;
    let mut index = end;
    while index > 0 {
        if let Some(option) = parse_option_start(lines[index - 1]) {
            located = Some((index - 1, option));
            break;
        }
        index -= 1;
    }
    let (mut start, first) = located?;
    if !block_tail_is_valid(lines, start, end, first.desc_col) {
        return None;
    }
    let mut desc_col = first.desc_col;
    let mut current = start;
    let mut blanks = 0;
    while current > 0 {
        let line = lines[current - 1];
        if let Some(option) = parse_option_start(line) {
            start = current - 1;
            if option.desc_col.is_some() {
                desc_col = option.desc_col;
            }
            blanks = 0;
            current -= 1;
            continue;
        }
        if line.trim().is_empty() {
            // 只允许一个空行,且必须夹在同一选项的两条续行之间。
            if blanks >= 1 {
                break;
            }
            let below = desc_col
                .map(|col| current < lines.len() && is_continuation(lines[current], col))
                .unwrap_or(false);
            let above = desc_col
                .map(|col| current >= 2 && is_continuation(lines[current - 2], col))
                .unwrap_or(false);
            if !(below && above) {
                break;
            }
            blanks += 1;
            current -= 1;
            continue;
        }
        match desc_col {
            Some(col) if is_continuation(line, col) => {
                blanks = 0;
                current -= 1;
            }
            _ => break,
        }
    }
    Some(start)
}

/// 最近编号行与下界之间的行必须都属于这条选项(续行 + 至多一个空行)。
fn block_tail_is_valid(lines: &[&str], start: usize, end: usize, desc_col: Option<usize>) -> bool {
    let mut blanks = 0;
    for line in &lines[start + 1..end] {
        if line.trim().is_empty() {
            blanks += 1;
            if blanks > 1 {
                return false;
            }
            continue;
        }
        let Some(col) = desc_col else { return false };
        if !is_continuation(line, col) {
            return false;
        }
        blanks = 0;
    }
    true
}

/// 一个**编号模型选项**的逻辑行:起始物理行 + 折行续行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ModelOption {
    /// 起始物理行(带 `N.` 的那一行)。
    pub(super) first: usize,
    /// 最后一条续行(没有续行时等于 `first`)。
    pub(super) last: usize,
    /// 行首编号(`N.` 里的 N,1 起)。
    pub(super) number: usize,
    /// 行上的标签(未规范化;折行截断会保留 `…`,从而**不**参与等值)。
    pub(super) label: String,
    /// 行首焦点标记(`❯`)。
    pub(super) focused: bool,
    /// 行上有 `✔`(当前模型)。
    pub(super) current: bool,
}

/// 单条编号行的解析结果。
struct OptionStart {
    number: usize,
    label: String,
    focused: bool,
    current: bool,
    /// 描述列(折行续行必须缩进到这一列);没有描述 → None。
    desc_col: Option<usize>,
}

/// 解析一条**编号选项起始行**(`[❯|↓|↑] N.  <label> [✔]  <description>`)。
///
/// 标签切在 `✔` 或第一段 ≥2 空格之前 —— 描述列 / 折行续行都由同一处推出。
/// 编号、`N.` 后的空格是**硬要求**:不认无编号行(那不是真实形状)。
fn parse_option_start(line: &str) -> Option<OptionStart> {
    let chars: Vec<char> = line.chars().collect();
    let mut index = chars.iter().position(|c| !c.is_whitespace())?;
    let mut focused = false;
    if !chars[index].is_ascii_digit() {
        // 任意单个非字母数字字形都可能是该版本的焦点 / 滚动标记;只有 `❯`
        // 才算**焦点**(其它字形不参与焦点计数,fail-closed 到 0 焦点)。
        focused = chars[index] == '❯';
        index += 1;
        while index < chars.len() && chars[index] == ' ' {
            index += 1;
        }
    }
    let digits = index;
    while index < chars.len() && chars[index].is_ascii_digit() {
        index += 1;
    }
    if index == digits || index + 1 >= chars.len() || chars[index] != '.' || chars[index + 1] != ' '
    {
        return None;
    }
    let number: usize = chars[digits..index]
        .iter()
        .collect::<String>()
        .parse()
        .ok()?;
    index += 1;
    while index < chars.len() && chars[index] == ' ' {
        index += 1;
    }
    if index >= chars.len() {
        return None;
    }
    let mut current = false;
    let mut label_end = chars.len();
    let mut cursor = index;
    while cursor < chars.len() {
        if CURRENT_MARKERS.contains(&chars[cursor]) {
            current = true;
            label_end = cursor;
            break;
        }
        if chars[cursor] == ' ' && cursor + 1 < chars.len() && chars[cursor + 1] == ' ' {
            label_end = cursor;
            break;
        }
        cursor += 1;
    }
    let label: String = chars[index..label_end].iter().collect();
    let label = label.trim().to_string();
    if label.is_empty() {
        return None;
    }
    let mut desc_col = None;
    let mut cursor = if current { label_end + 1 } else { label_end };
    while cursor + 1 < chars.len() {
        if chars[cursor] == ' ' && chars[cursor + 1] == ' ' {
            let mut next = cursor;
            while next < chars.len() && chars[next] == ' ' {
                next += 1;
            }
            if next < chars.len() {
                desc_col = Some(next);
            }
            break;
        }
        cursor += 1;
    }
    Some(OptionStart {
        number,
        label,
        focused,
        current,
        desc_col,
    })
}

/// 折行续行:前 `desc_col` 列全是空格,且该列有内容。
fn is_continuation(line: &str, desc_col: usize) -> bool {
    let chars: Vec<char> = line.chars().collect();
    chars.len() > desc_col && chars[..desc_col].iter().all(|c| *c == ' ') && chars[desc_col] != ' '
}

/// 区域里的**逻辑行**序列:每个编号选项 + 它的折行续行。
///
/// 空行只允许一个,且必须夹在同一选项的续行之间(真实帧的描述折行里会出现
/// 一个空行);任何其它行都会结束当前选项。**绝不**把相邻选项拼起来。
pub(super) fn parse_model_options(screen: &str, region: PickerRegion) -> Vec<ModelOption> {
    let lines: Vec<(usize, &str)> = region.lines(screen).collect();
    let mut options = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let (line_no, text) = lines[index];
        let Some(start) = parse_option_start(text) else {
            index += 1;
            continue;
        };
        let mut last = line_no;
        let mut next = index + 1;
        let mut blanks = 0;
        while next < lines.len() {
            let (no, line) = lines[next];
            if parse_option_start(line).is_some() {
                break;
            }
            if line.trim().is_empty() {
                blanks += 1;
                if blanks > 1 {
                    break;
                }
                next += 1;
                continue;
            }
            let Some(col) = start.desc_col else { break };
            if !is_continuation(line, col) {
                break;
            }
            blanks = 0;
            last = no;
            next += 1;
        }
        options.push(ModelOption {
            first: line_no,
            last,
            number: start.number,
            label: start.label,
            focused: start.focused,
            current: start.current,
        });
        index = next.max(index + 1);
    }
    options
}

/// 标签规范化:折叠空白 + trim。**不做模糊匹配**。
fn normalize_anchor(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn option_matches(option: &ModelOption, labels: &[String], exclude: &[&str]) -> bool {
    let lower = option.label.to_lowercase();
    if exclude.iter().any(|token| lower.contains(token)) {
        return false;
    }
    let normalized = normalize_anchor(&option.label);
    !normalized.is_empty()
        && labels
            .iter()
            .any(|label| normalize_anchor(label) == normalized)
}

/// 目标行的**唯一**索引;0 行或多行都返回 None(fail-closed)。
fn unique_target_index(
    options: &[ModelOption],
    labels: &[String],
    exclude: &[&str],
) -> Option<usize> {
    let mut hits = options
        .iter()
        .enumerate()
        .filter(|(_, option)| option_matches(option, labels, exclude));
    let (index, _) = hits.next()?;
    if hits.next().is_some() {
        return None;
    }
    Some(index)
}

/// 带 `✔` 的唯一选项索引(0 / 多行 → None)。
fn unique_current_index(options: &[ModelOption]) -> Option<usize> {
    let mut hits = options
        .iter()
        .enumerate()
        .filter(|(_, option)| option.current);
    let (index, _) = hits.next()?;
    if hits.next().is_some() {
        return None;
    }
    Some(index)
}

/// 唯一焦点选项索引;焦点不唯一 → None。
fn focused_option_index(options: &[ModelOption]) -> Option<usize> {
    let mut hits = options
        .iter()
        .enumerate()
        .filter(|(_, option)| option.focused);
    let (index, _) = hits.next()?;
    if hits.next().is_some() {
        return None;
    }
    Some(index)
}

/// 有界滚动的结果:找到与否 + 是否**真的到过列表边界**。
///
/// `saw_boundary` 只在「该方向**先见过真实焦点位移**、随后又**连续
/// 两次**方向键**已写**、画面在单步时限内没有变化」时置位
/// (`Driver::press_list_boundary` 的 `Ok(None)`)。位移的确证是**结构化
/// 低成本**的:只读同帧唯一有效焦点的**固定编号**,每一方向比较前后两张
/// 可判定帧,编号确实沿按键方向变化才算 —— 纯 label / `✔` 变化、焦点
/// 缺失 / 多焦点、重复编号都不提供位移证明(复审 2026-11-21;旧指纹把
/// label/✔ 与 None→Some 算作位移,不可接受)。**最新帧焦点未知时不确认
/// 边界**(不知道自己停在哪儿)。单次无变化可能只是 TUI 吞键 / 慢重绘;
/// **纯吞键 / chrome 重绘**下的「两次无变化」同样不构成边界证明(台账
/// 249:把「未扫完」误报成数据层 unsupported 会冤杀合法目标)。瞬时读
/// 失败 / 预算耗尽 / 身份变化都会提前 `Err`,绝不会把现场不可读说成
/// 「数据层不支持」。
#[derive(Debug)]
pub(super) struct ScrollSearch {
    pub(super) screen: String,
    pub(super) found: bool,
    pub(super) saw_boundary: bool,
    /// 滚动过程中**任一成功解析的帧**里出现过折行截断(`…`)。跨帧聚合:
    /// 中途见过截断,「没找到」就不能证明「不可选」——即使最终边界帧干净。
    pub(super) saw_truncated: bool,
}

/// 该帧唯一有效焦点的**固定编号**(选项的 `N.`);焦点缺失或多焦点
/// → None(该帧对位移判定不可读,但区域可能仍可读 —— 由调用方据此
/// 保守)。label / `✔` 不参与,重复编号自然不提供位移证明。
fn focused_option_number(screen: &str, region: PickerRegion) -> Option<usize> {
    let options = parse_model_options(screen, region);
    let index = focused_option_index(&options)?;
    Some(options[index].number)
}

/// 在**已打开的**模型 picker 里做**有界**滚动,直到 `found(screen, region)`
/// 成立。
///
/// 三条硬纪律(独立审查 I1 / I2):
/// - **滚动前必须已经证明模型 picker 区域存在** —— 区域认不出时一个方向键
///   都不发(否则可能把 ↓/↑ 打进 composer / 用户草稿);
/// - 滚动中区域**丢失** → 立刻 `verify_failed`,不继续发方向键;
/// - 只有「该方向**先见过真实选项/焦点位移**、再**连续两次**「方向键已写、
///   画面不再变化」(`press_list_boundary` 的 `Ok(None)`)才算**真实列表
///   边界**;单次无变化可能只是吞键 / 慢重绘,纯吞键 / chrome 重绘下的
///   「两次无变化」也不能证明扫完(台账 249)——否则按 not_proven 交付。
///   成功拿到新帧(`Ok(Some)`)清零连续计数;**真实位移**只认同帧唯一焦点
///   编号沿按键方向变化(label / `✔` / chrome 重绘不算,焦点未知的帧
///   不参与比较),且最新帧焦点未知时不确认边界。瞬时读失败、预算
///   耗尽、写失败、身份变化一律原样 `Err`,绝不把现场不可读误报成数据层
///   unsupported。
///
/// 每一步都走 `drv.press_list_boundary`(身份 / 实例代号 / 字段预算 / 帧闸
/// 全在)。方向不是固定的:按汇总行可证的总行数选择**较近的一端**先扫
/// (目标在上方 / 下方且首屏外都能在 20 行内到达),再折回另一端;汇总行
/// 不可用时回退「先上」。
pub(super) fn scroll_model_picker(
    drv: &mut Driver,
    screen: &str,
    found: impl Fn(&str, PickerRegion) -> bool,
) -> Result<ScrollSearch, FieldError> {
    scroll_model_picker_in(drv, screen, ListStepPhase::Apply, found)
}

/// 按指定列表阶段(`Apply` / `VerifyReopen`)做**有界**滚动。
pub(super) fn scroll_model_picker_in(
    drv: &mut Driver,
    screen: &str,
    phase: ListStepPhase,
    found: impl Fn(&str, PickerRegion) -> bool,
) -> Result<ScrollSearch, FieldError> {
    let mut screen = screen.to_string();
    let Some(region) = model_region(&screen) else {
        return Err(FieldError::verify_failed());
    };
    let mut saw_truncated = has_truncated_option(&screen, region);
    if found(&screen, region) {
        return Ok(ScrollSearch {
            screen,
            found: true,
            saw_boundary: false,
            saw_truncated,
        });
    }
    // 方向策略(独立审查 I-2):当前行可能在列表中间,目标可能在**上方**
    // 或**下方**且首屏外。固定「先下后上」会在 20 模型下把整份列表走到
    // 底再折回,耗尽共享 32 步。这里按**可证的**总行数(滚动汇总行)选择
    // **较近的一端**先扫;选错方向也仍会扫另一侧,只是可能多花步数 ——
    // 没有汇总行时不猜总数,回退「先上」(目标在上方的常见失败先修)。
    let options = parse_model_options(&screen, region);
    let up_first = match (
        focused_option_index(&options),
        summary_row_count(&screen, &options),
    ) {
        (Some(index), Some(total)) => {
            let number = options[index].number.min(total);
            number.saturating_sub(1) <= total.saturating_sub(number)
        }
        _ => true,
    };
    let directions = if up_first {
        [RuntimeKey::Up, RuntimeKey::Down]
    } else {
        [RuntimeKey::Down, RuntimeKey::Up]
    };
    let mut saw_boundary = false;
    // 位移判定的滚动基准:上一张**可判定**帧的唯一焦点编号(None = 尚无
    // 基准),跨方向延续(换方向后的第一键与上一方向的最后帧比较)。
    let mut last_judged_number = focused_option_number(&screen, region);
    // 最新帧是否读得出唯一焦点:确认边界的前提(最新帧焦点未知 → 不确认)。
    let mut latest_focus_known = last_judged_number.is_some();
    for direction in directions {
        // 同一方向上的「画面没变化」连续计数:单次可能是 TUI 吞键 / 慢重绘
        // (帧还没来得及重画),不能据此断言列表到底。连续两次才确认边界,
        // 且只有该方向已见过真实位移、最新帧焦点可读时才算证明;一旦拿到
        // 新帧(滚动其实还在继续)立即清零。
        let mut unchanged_in_a_row = 0usize;
        let mut saw_real_movement = false;
        let moving_down = matches!(direction, RuntimeKey::Down);
        for _ in 0..RUNTIME_LIST_MAX_STEPS {
            match drv.press_list_boundary_in(phase, direction.clone()) {
                Ok(Some(next)) => {
                    unchanged_in_a_row = 0;
                    screen = next;
                    let Some(region) = model_region(&screen) else {
                        return Err(FieldError::verify_failed());
                    };
                    // 每一帧成功解析区域都聚合;截断行可能只在滚动中途可见。
                    saw_truncated |= has_truncated_option(&screen, region);
                    if found(&screen, region) {
                        return Ok(ScrollSearch {
                            screen,
                            found: true,
                            saw_boundary,
                            saw_truncated,
                        });
                    }
                    // 真实位移:只有「同帧唯一焦点编号沿按键方向变化」才算。
                    // label / `✔` / chrome 变化不动编号;焦点未知的帧不参与
                    // 比较(与上一张可判定帧之间留空,保守)。
                    match focused_option_number(&screen, region) {
                        Some(number) => {
                            latest_focus_known = true;
                            if let Some(previous) = last_judged_number {
                                if (moving_down && number > previous)
                                    || (!moving_down && number < previous)
                                {
                                    saw_real_movement = true;
                                }
                            }
                            last_judged_number = Some(number);
                        }
                        None => latest_focus_known = false,
                    }
                }
                // 键已写、画面没变化:单次不成立(可能被吞 / 慢重绘),只有
                // **连续两次**、该方向**见过真实位移**且最新帧焦点可读,
                // 才确认这一侧真的到底;否则按「未扫完」换方向,绝不把吞键 /
                // 重绘 / 焦点暂缺说成边界。
                Ok(None) => {
                    unchanged_in_a_row += 1;
                    if unchanged_in_a_row >= 2 {
                        if saw_real_movement && latest_focus_known {
                            saw_boundary = true;
                        }
                        break;
                    }
                }
                // 瞬时读失败 / 预算耗尽 / 写失败 / 身份变化:不是边界。
                Err(error) => return Err(error),
            }
        }
    }
    Ok(ScrollSearch {
        screen,
        found: false,
        saw_boundary,
        saw_truncated,
    })
}

/// 该帧里是否有**折行截断**的编号逻辑行(`…` 结尾的标签)。
fn has_truncated_option(screen: &str, region: PickerRegion) -> bool {
    parse_model_options(screen, region)
        .iter()
        .any(|option| option.label.ends_with('…'))
}

/// 焦点导航:**每一帧**都用同一份逻辑行解析重新定位目标行,逐字确认目标
/// 唯一、焦点唯一且落在它身上;方向与共享实现一致(Down/Up),不改提交与
/// 关闭语义。
fn navigate_model_to_target(
    drv: &mut Driver,
    spec: &PickerSpec,
    screen: String,
) -> Result<(), FieldError> {
    let mut screen = screen;
    for _ in 0..RUNTIME_MAX_STEPS {
        let region = model_region(&screen).ok_or_else(FieldError::verify_failed)?;
        let options = parse_model_options(&screen, region);
        let target = unique_target_index(&options, &spec.labels, &spec.exclude)
            .ok_or_else(FieldError::verify_failed)?;
        let focused = focused_option_index(&options).ok_or_else(FieldError::verify_failed)?;
        if focused == target {
            return Ok(());
        }
        let key = if options[target].first > options[focused].first {
            RuntimeKey::Down
        } else {
            RuntimeKey::Up
        };
        screen = drv.press(key)?;
    }
    Err(FieldError::verify_failed())
}

/// 开 `/model` → 发现区域(必要时严格页脚回退)→ 有界滚动到目标行 →
/// 焦点导航。与共享 `focus_picker_row` 的差别只在**区域发现 + 滚动**;
/// 提交键、picker 闭合证明由调用方保持原样。
pub(super) fn focus_claude_model_row(
    drv: &mut Driver,
    spec: &PickerSpec,
) -> Result<(), FieldError> {
    // 焦点标记是**硬前提**(与共享 `focus_picker_row` 同款):焦点无法用纯
    // 文本表达 → 连 picker 都不开(零写入)。
    if spec.focus_markers.is_empty() {
        return Err(FieldError::unsupported());
    }
    let screen = drv.open_picker(
        &spec.open,
        spec.evidence,
        spec.footer,
        &spec.close_markers,
        spec.separator_when_footer_missing,
        spec.command_menu.as_ref(),
    )?;
    drv.observe_picker_anchors(&screen);
    let search = scroll_model_picker(drv, &screen, |s, region| {
        // 目标匹配只认**编号逻辑行的完整锚点等值**(不模糊包含、不跨选项)。
        unique_target_index(&parse_model_options(s, region), &spec.labels, &spec.exclude).is_some()
    })?;
    if !search.found {
        // 只有「区域已证明 + 方向键真的按到列表边界仍没有目标」= 数据层明确
        // 不可选(与共享 `focus_picker_row` 的 unsupported 同义);其余
        // (区域认不出 / 瞬时读失败 / 预算耗尽)一律 not_proven。
        //
        // 额外:滚动过程中**任一帧**出现过折行截断(`…`)时,「没找到」不能
        // 证明「不可选」—— 截断行无法做逐字等值 → not_proven。必须用**跨帧
        // 聚合**值:截断行可能只在滚动中途可见,最后停在干净的边界帧。
        return Err(if search.saw_boundary && !search.saw_truncated {
            FieldError::unsupported()
        } else {
            FieldError::verify_failed()
        });
    }
    navigate_model_to_target(drv, spec, search.screen)
}

/// `/model` picker:定位别名行 → 焦点导航 → `s`(仅当前会话)→ 核验。
///
/// **目录解析失败即 unsupported,零写入**(2026-10-30 最终评审 IMPORTANT 2
/// 的补漏):解析失败时**不得**退回「按 slug / 完整别名模糊匹配」的旧口径
/// —— 那会命中**另一个 provider** 的同名模型行,把模型切错。所以失败
/// 必须在**开 picker 之前**就返回。
fn apply_model(drv: &mut Driver, alias: &str) -> Result<(), FieldError> {
    // 目录解析的**外层**错误不是数据层结论(2026-11-14 #185,与 opencode
    // 61adb1ea 同型):读闸竞争 / 采样超时的 `runtime_session_unavailable:*`
    // 是瞬时、可重试的 `verify_failed`;`runtime_session_gone:*` /
    // `agent_runtime_instance_changed` 是实例换代。只有数据层明确证明目标
    // 不可用(`agent_runtime_unsupported`)才 unsupported —— blanket 映射会
    // 把一次可重试的读缺口写成「不支持」。
    let target = drv
        .session
        .model_target(alias)
        .map_err(|error| classify_session_error(&error))?;
    let spec = model_spec(alias, target.as_ref());
    focus_claude_model_row(drv, &spec)?;
    let screen = drv.press(spec.commit.clone())?;
    // 提交闭合:提交被忽略时 picker 还开着 —— 那就不算生效(而且下一个
    // 字段绝不许往还开着的 picker 里打字)。
    if !drv.picker_closed_after_commit(&screen) {
        return Err(FieldError::verify_failed());
    }
    // 核验:重开 picker 看目标行是否带「当前模型」标记(✔)。picker 已关,
    // 重开一次核验(核验完 Escape 关闭)。
    if current_model_marked(drv, &spec)? {
        return Ok(());
    }
    Err(FieldError::verify_failed())
}

/// 重开 picker,看目标行(在 picker 区域里)是否带「当前模型」标记。
///
/// 只认**picker 区域里**的目标行:重开 picker 后按实测标题重新发现区域,
/// 找不到区域就当没看到标记(不拿整屏的同名文字当证据)。
///
/// 重开的 picker 也要登记 —— 中途出错时由字段收尾的清理负责关它。
fn current_model_marked(drv: &mut Driver, spec: &PickerSpec) -> Result<bool, FieldError> {
    let screen = drv.open_picker(
        &spec.open,
        spec.evidence,
        spec.footer,
        &spec.close_markers,
        false,
        None,
    )?;
    drv.observe_picker_anchors(&screen);
    // 20 模型时标题可能被挤出屏幕:目标行也可能不在首屏 → 先有界滚动把它
    // 带入可见区,再按同一区域判据定位(✔ 语义与关闭证明不变)。使用独立的
    // `VerifyReopen` 48 步列表预算,避免 apply 阶段长滚动耗尽核验滚动余量。
    let search = scroll_model_picker_in(drv, &screen, ListStepPhase::VerifyReopen, |s, region| {
        // 目标匹配只认**编号逻辑行的完整锚点等值**(不模糊包含、不跨选项)。
        unique_target_index(&parse_model_options(s, region), &spec.labels, &spec.exclude).is_some()
    })?;
    if !search.found {
        // 核验路径找不到目标 = 本次写入未被观察到(not_proven),不改判成
        // unsupported(数据层闭集结论属于 apply)。
        return Err(FieldError::verify_failed());
    }
    let screen = search.screen;
    let region = model_region(&screen).ok_or_else(FieldError::verify_failed)?;
    let options = parse_model_options(&screen, region);
    let target = unique_target_index(&options, &spec.labels, &spec.exclude)
        .ok_or_else(FieldError::verify_failed)?;
    // `✔` 在编号逻辑行的起始物理行上(折行描述不参与)。
    let marked = options[target].current;
    // 关掉重开的 picker,并**证明**它真的关了(证明不了 → 字段失败,
    // 由收尾清理兜底,不许留一个没人管的 picker)。
    let screen = drv.press(RuntimeKey::Escape)?;
    if !drv.picker_closed_after_commit(&screen) {
        return Err(FieldError::verify_failed());
    }
    Ok(marked)
}

/// 只读原生探测(Task 6J / 6K):
///
/// - model:重开 `/model` picker,读「当前模型」行的 `✔` 标记,反查目录行
///   得到**别名**(闭集 token;Claude 状态栏没有模型段,绑定兜底不是当轮
///   真实证据);
/// - thinking(Task 6K):重开 `/effort` slider,读 `▲` 指示的**当前档位**
///   (状态栏没有思考段;slider 刻度是 Claude 闭集
///   `low/medium/high/xhigh/max/auto` 的生产投影);
/// - permission(Task 6K):**零按键**的已核验状态栏只读投影(catalog
///   status_patterns 是真实屏幕解析,不是绑定兜底)—— 读到的值归一后
///   不在闭集(`manual/accept edits/plan/auto`)里 → 固定 `"unknown"`。
///
/// 这是这些字段的当轮真实基线 / fresh C 出厂默认的**唯一**证据来源
/// (thinking / model 不上状态栏;permission 的状态栏段是真实屏幕解析)。
///
/// - model / thinking 探测只发命令正文 + Enter + Escape(只读交互,
///   **绝不按提交键** `s` / Enter —— 那会改当前会话或写成默认);
///   permission 探测一个键都不发;
/// - 证据口径与字段核验完全同款(picker 区域 / slider_focus /
///   verified_status);picker 必须被证明关掉,关不掉 → 收尾兜底再关一次,
///   仍失败 → `cleanup_failed`(不留无人管的 picker);
/// - 读到真实值但不在闭集 → 固定 `"unknown"` token(与 codex 探测同款
///   语义,不猜、不换档);读不到证据 → `verify_failed`(not_proven)。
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
    let mut drv = Driver::new(session, "claude-code");
    drv.begin_field(1);
    let result = match field {
        RuntimeConfigField::Model => probe_current_model(&mut drv, model_rows),
        RuntimeConfigField::Thinking => probe_current_effort(&mut drv),
        RuntimeConfigField::Permission => probe_current_permission(&mut drv),
    };
    // 收尾纪律(与 apply_in_order 同款):picker 必须已经被证明关掉 ——
    // 错误路径这里兜底关一次;关不掉 → cleanup_failed,绝不把「picker 还
    // 开着」报成探测成功(permission 探测没开 picker,picker_open 恒 false)。
    if drv.picker_open() && !close_picker(&mut drv) {
        return Err(FieldError::cleanup_failed());
    }
    result
}

/// 开 picker → 读 ✔ 行反查别名 → Escape 并证明关闭。
fn probe_current_model(
    drv: &mut Driver,
    model_rows: &[ProbeModelRow],
) -> Result<String, FieldError> {
    // 与 apply 的 model_spec 同款开 picker 序列(只读:不导航、不提交)。
    let screen = drv.open_picker(
        &[RuntimeKey::Text("/model".into()), RuntimeKey::Enter],
        MODEL_EVIDENCE,
        FOOTER,
        &[],
        false,
        None,
    )?;
    drv.observe_picker_anchors(&screen);
    // 20 模型时当前模型行(✔)也可能不在首屏:有界滚动到「逻辑行里恰好
    // 一条 ✔ 行」为止(零行/多行 → 搜索耗尽 → verify_failed,与旧的歧义
    // 判据同义)。折行行按编号逻辑行读取,`✔` 只看起始物理行。
    let search = scroll_model_picker(drv, &screen, |s, region| {
        unique_current_index(&parse_model_options(s, region)).is_some()
    })?;
    if !search.found {
        return Err(FieldError::verify_failed());
    }
    let resolved = resolve_current_model(&search.screen, model_rows);
    // 关掉 picker 并**证明**它真的关了(证明不了 → 字段失败,由收尾
    // 清理兜底,不许留一个没人管的 picker)。
    let closed = match drv.press(RuntimeKey::Escape) {
        Ok(screen) => drv.picker_closed_after_commit(&screen),
        Err(_) => false,
    };
    if !closed {
        return Err(FieldError::verify_failed());
    }
    resolved
}

/// 开 slider → 读 `▲` 当前档位 → Escape 并证明关闭(Task 6K)。
///
/// 与 apply 的 `apply_effort` 同款开 slider 序列(只读:不导航、不提交,
/// **绝不按 `s`**)。slider 不在屏上(这个版本没有这个控件)= 读不到当前
/// 档位 → verify_failed(not_proven;apply 路径才是 unsupported)。
fn probe_current_effort(drv: &mut Driver) -> Result<String, FieldError> {
    let screen = drv.open_picker(
        &[RuntimeKey::Text("/effort".into()), RuntimeKey::Enter],
        EFFORT_EVIDENCE,
        FOOTER,
        &[],
        false,
        None,
    )?;
    drv.observe_picker_anchors(&screen);
    let resolved = (|| {
        let region = discover_region(&screen, EFFORT_EVIDENCE, FOOTER, false)
            .ok_or_else(FieldError::verify_failed)?;
        // slider_focus 只认「全是已知档位名的行」,返回值恒在 EFFORT_LEVELS
        // 闭集里(刻度外的真实值读不出来 → verify_failed,不猜)。
        slider_focus(&screen, region)
            .map(|(level, _order)| level)
            .ok_or_else(FieldError::verify_failed)
    })();
    // 关掉 slider 并**证明**它真的关了(证明不了 → 字段失败,由收尾
    // 清理兜底,不许留一个没人管的 slider)。
    let closed = match drv.press(RuntimeKey::Escape) {
        Ok(screen) => drv.picker_closed_after_commit(&screen),
        Err(_) => false,
    };
    if !closed {
        return Err(FieldError::verify_failed());
    }
    resolved
}

/// 已核验状态栏的**零按键**只读投影(Task 6K)。
///
/// claude 状态栏有权限段(catalog status_patterns:`⏵⏵ auto mode on` /
/// `⏸ manual mode on` 这类行),`verified_status` 解析它就是生产核验路径
/// (`apply_permission`)的同一证据口径 —— 这是真实屏幕解析,不是绑定
/// 兜底。读到的值按 `status_matches` 同一口径归一(trim/lowercase,
/// `-`/`_` → 空格)后落在闭集里 → 返回闭集 token;闭集外 → 固定
/// `"unknown"`(读到真实值但不可作为往返锚点);状态栏没有权限段 →
/// verify_failed(not_proven)。
fn probe_current_permission(drv: &mut Driver) -> Result<String, FieldError> {
    let value = drv
        .verified_status()?
        .permission
        .ok_or_else(FieldError::verify_failed)?;
    let normalized = value.trim().to_lowercase().replace(['-', '_'], " ");
    if PERMISSION_LEVELS.contains(&normalized.as_str()) {
        Ok(normalized)
    } else {
        Ok("unknown".to_string())
    }
}

/// 在 picker 区域里找「当前模型」的**编号逻辑行**(✔),按完整锚点等值反查目录行。
fn resolve_current_model(screen: &str, model_rows: &[ProbeModelRow]) -> Result<String, FieldError> {
    let region = model_region(screen).ok_or_else(FieldError::verify_failed)?;
    let options = parse_model_options(screen, region);
    // 带 ✔ 的逻辑行必须恰好一行(零行 = 读不到;多行 = 歧义画面)。
    let Some(index) = unique_current_index(&options) else {
        return Err(FieldError::verify_failed());
    };
    let normalized = normalize_anchor(&options[index].label);
    // 反查:✔ 行的完整锚点等值命中目录行(不模糊包含、不跨选项)。
    let mut hits = model_rows.iter().filter(|row| {
        row.labels
            .iter()
            .any(|label| normalize_anchor(label) == normalized)
    });
    let Some(row) = hits.next() else {
        // 读到真实 ✔ 行,但它不是任何目录行(不在闭集)→ 固定 unknown
        // token(可往返性由调用方按生产弹窗候选再判;不猜、不换档)。
        return Ok("unknown".to_string());
    };
    if hits.next().is_some() {
        // 命中多个目录行 = 歧义,不猜。
        return Err(FieldError::verify_failed());
    }
    Ok(row.alias.clone())
}

/// `/effort` slider:左右调档 → `s`(仅当前会话)→ 核验。
fn apply_effort(drv: &mut Driver, target: &str) -> Result<(), FieldError> {
    let open = vec![RuntimeKey::Text("/effort".into()), RuntimeKey::Enter];
    let screen = drv.open_picker(&open, EFFORT_EVIDENCE, FOOTER, &[], false, None)?;
    drv.observe_picker_anchors(&screen);
    // slider 不在屏上 → 该版本没有这个控件(区域发现失败即 unsupported)。
    let region = discover_region(&screen, EFFORT_EVIDENCE, FOOTER, false)
        .ok_or_else(FieldError::unsupported)?;
    // slider 不在屏上 → 该版本没有这个控件。
    let (current, order) = slider_focus(&screen, region).ok_or_else(FieldError::unsupported)?;
    if !order.iter().any(|level| level == target) {
        // 目标档位不在当前 slider 的刻度里 → 不可达。
        return Err(FieldError::unsupported());
    }
    if current == target {
        // 已是目标档位 → 关掉 slider 并证明它关了。
        let screen = drv.press(RuntimeKey::Escape)?;
        if !drv.picker_closed_after_commit(&screen) {
            return Err(FieldError::verify_failed());
        }
        return Ok(());
    }
    let mut screen = screen;
    let mut reached = false;
    for _ in 0..RUNTIME_MAX_STEPS {
        let region = discover_region(&screen, EFFORT_EVIDENCE, FOOTER, false)
            .ok_or_else(FieldError::verify_failed)?;
        let (current, order) =
            slider_focus(&screen, region).ok_or_else(FieldError::verify_failed)?;
        if current == target {
            reached = true;
            break;
        }
        let Some(target_index) = order.iter().position(|level| level == target) else {
            return Err(FieldError::unsupported());
        };
        let Some(current_index) = order.iter().position(|level| *level == current) else {
            return Err(FieldError::verify_failed());
        };
        let key = if current_index < target_index {
            RuntimeKey::Right
        } else {
            RuntimeKey::Left
        };
        screen = drv.press(key)?;
    }
    if !reached {
        // 没走到目标档位 —— 绝不能提交(那会把**别的**档位应用出去)。
        return Err(FieldError::verify_failed());
    }
    let screen = drv.press(RuntimeKey::Char('s'))?;
    // 提交闭合:提交被忽略时 slider 还开着 —— **光标位置不算生效证据**
    // (那只是我们把光标停在了那里),必须证明提交真的被接受。
    if !drv.picker_closed_after_commit(&screen) {
        return Err(FieldError::verify_failed());
    }
    // 核验:重开 slider,读它**当前的**档位(重开后的画面才反映会话里的
    // 生效值)。重开的 slider 也要登记 —— 中途失败时由收尾清理关掉它。
    let screen = drv.open_picker(&open, EFFORT_EVIDENCE, FOOTER, &[], false, None)?;
    drv.observe_picker_anchors(&screen);
    let region = discover_region(&screen, EFFORT_EVIDENCE, FOOTER, false)
        .ok_or_else(FieldError::verify_failed)?;
    let level = slider_focus(&screen, region).map(|(level, _)| level);
    let applied = level.as_deref() == Some(target);
    // 关掉重开的 slider,并证明它真的关了(证明不了 → 字段失败,不许留
    // 一个没人管的 slider 给后面的字段)。
    let screen = drv.press(RuntimeKey::Escape)?;
    if !drv.picker_closed_after_commit(&screen) {
        return Err(FieldError::verify_failed());
    }
    if applied {
        Ok(())
    } else {
        Err(FieldError::verify_failed())
    }
}

/// slider 当前聚焦的档位 + 刻度上的档位顺序。
///
/// 实测画面:刻度行上方一个 `▲`,档位名在它下面一行
/// (`low     medium     high     xhigh      max`)。▲ 的**列位置**落在哪个
/// 档位名上,哪个档位就是当前档位。
pub(super) fn slider_focus(screen: &str, region: PickerRegion) -> Option<(String, Vec<String>)> {
    let lines: Vec<&str> = screen.lines().collect();
    let (_, ruler) = region.lines(screen).find(|(_, line)| line.contains('▲'))?;
    let marker_column = ruler.chars().position(|c| c == '▲')?;
    for line in lines
        .iter()
        .skip(region.start)
        .take(region.end.saturating_sub(region.start))
    {
        let trimmed = line.trim_end();
        let levels_line = trimmed
            .strip_suffix("Tab to toggle")
            .map(str::trim_end)
            .unwrap_or(trimmed);
        let spans = token_spans(levels_line);
        // **只认「档位名那一行」**:这一行的 token 必须**全是**已知档位名
        // (至少两个)。
        //
        // 2026-10-30(最终评审 IMPORTANT 7 真机验收,Claude Code v2.1.312
        // 实测帧):slider 区域里还夹着 transcript 的历史说明行 ——
        // `⎿  Set effort level to max (this session only): Maximum
        // capability with deepest reasoning. May use excessive tokens …`
        // —— 那一行里也有 "max",而且 ▲ 的列恰好落在某个**普通词**
        // ("use")上。旧实现把「marker 列落在哪个 token 上」直接当档位
        // → 核验读到 "use" → 明明生效了却判 `verify_failed`。
        let levels: Vec<(usize, String)> = spans
            .iter()
            .map(|(start, token)| (*start, token.to_lowercase()))
            .filter(|(_, token)| EFFORT_LEVELS.contains(&token.as_str()))
            .collect();
        if levels.len() < 2 || levels.len() != spans.len() {
            continue;
        }
        for (start, token) in &levels {
            let end = start + token.chars().count();
            if marker_column >= *start && marker_column < end {
                let order: Vec<String> = levels.iter().map(|(_, token)| token.clone()).collect();
                return Some((token.clone(), order));
            }
        }
    }
    None
}

/// Permission:Shift+Tab 有界循环,每步复核状态栏。
///
/// 当前模式读不到 → 不盲按(spec §6.3「当前模式未知则失败而不盲按」)。
fn apply_permission(drv: &mut Driver, target: &str) -> Result<(), FieldError> {
    let status = drv.verified_status()?;
    let current = status.permission.ok_or_else(FieldError::verify_failed)?;
    if status_matches(&current, target) {
        return Ok(());
    }
    // isolated-test 验收标记:Permission 走 Shift+Tab 循环(生产路径**不开
    // picker**),但它同样是真实的原生交互序列,必须留下与 picker 路径
    // 同款的零正文标记(与 codex 直参 / claude thinking 的 slider 路径
    // 同一套证据口径;已是目标值时零按键零标记)。标记落在**首键之前**:
    // 只证明交互**尝试**,不证明 applied。
    crate::verify_trace::log_open_sequence();
    for _ in 0..RUNTIME_MAX_STEPS {
        drv.press(RuntimeKey::BackTab)?;
        let status = drv.verified_status()?;
        let observed = status.permission.ok_or_else(FieldError::verify_failed)?;
        if status_matches(&observed, target) {
            return Ok(());
        }
        if status_matches(&observed, &current) {
            // 转回起点:目标模式不在本版本的循环里。
            return Err(FieldError::unsupported());
        }
    }
    Err(FieldError::verify_failed())
}
