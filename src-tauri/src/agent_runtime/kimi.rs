//! Kimi Code 原生运行时适配器(2026-10-29,spec §6.3)。
//!
//! 适配依据为Kimi Code 的既有帧契约；**Permission 字段按 2026-11-06
//! 隔离环境里的 Kimi Code 2.5.0 真实帧重校**：
//!
//! - `/model` picker:`Select a model  (type to search)`,
//!   页脚 `Tab toggle provider · ↑↓ navigate · Enter select · Alt+S
//!   session-only · Esc cancel`,焦点行带 `❯`,当前行带 `← current`;
//! - `/effort` picker:`Select thinking effort`,
//!   页脚 `←→ switch · Enter select · Alt+S session-only · Esc cancel`,
//!   档位在**同一行**(实测 2.5.0:`Off Minimal Low Medium [ High ] Xhigh Max`),
//!   **当前档位带方括号**;提交用 `Alt+S`(session-only);
//!   提交后**重开 picker 读当前档位**核验 —— 2.5.0 的 footer 只在模型
//!   声明了思考能力时才渲染 `thinking:` 段,状态栏不是可靠来源;
//! - `/permission` picker(2.5.0 实测):`Select permission mode`,
//!   页脚 `↑↓ navigate · Enter select · Esc cancel`,三个选项
//!   `Always Ask` / `Ask When Needed` / `Never Ask`,**每行下面各带一句
//!   说明**(说明行不参与焦点导航),焦点行带 `❯`,当前档位行带 `← current`;
//! - Plan不在该picker里；本适配器不发Plan开关。
//!
//! **提交键**:模型与档位都用 **`Alt+S`(session-only)** —— 页脚写明
//! `Enter select` 与 `Alt+S session-only` 是两回事,`Enter` 会把选择写成
//! 默认值(全局副作用)。**Permission 的 `/permission` 页脚没有 `Alt+S`**
//! —— 它只有 `Enter select`;隔离环境三实例验收证明这里的 `Enter`
//! **只改当前会话**(同 HOME 的第二实例不变、全新默认实例仍是默认、
//! `config.toml` 无 `default_permission_mode` 写入),所以 Permission 用
//! `Enter` 提交。
//!
//! 区域证据(CRITICAL 2):受支持picker的**原生标题**是唯一被承认的
//! 「picker 开着」证据;标题没出现就 `unsupported`,绝不在整屏里找目标行。

use kaya_core::agents::runtime_config::{
    ModelTarget, RuntimeConfigField, RuntimeConfigOutcome, RuntimeConfigPatch,
    RUNTIME_ERR_INSTANCE_CHANGED, RUNTIME_ERR_UNSUPPORTED, RUNTIME_ERR_VERIFY_FAILED,
};

use super::{
    alias_candidates, apply_in_order, classify_session_error, discover_region,
    focus_picker_row_with_content_wait, has_current_marker, locate_row, navigate_to_target,
    picker_has_content_rows, status_matches, token_spans, CommandMenuEvidence, Driver, FieldError,
    PickerRegion, PickerSpec, RuntimeAdapter, RuntimeKey, RuntimeSession, RUNTIME_MAX_STEPS,
};

/// 实测焦点标记(三张 picker 行首 `❯`)。
const FOCUS_MARKERS: &[&str] = &["❯"];
/// 实测「当前模型」标记(`/model` picker 的当前行带 `← current`)。
const CURRENT_MARKERS: &[&str] = &["← current"];
/// 实测 picker 标题(区域发现的证据)。
const MODEL_EVIDENCE: &[&str] = &["Select a model"];
const EFFORT_EVIDENCE: &[&str] = &["Select thinking effort"];
/// 实测 `/permission` picker 标题(Kimi Code 2.5.0)。
const PERMISSION_EVIDENCE: &[&str] = &["Select permission mode"];
/// 实测页脚(区域的下界)。
const FOOTER: &[&str] = &["Esc cancel"];

/// Kimi Code 的「/ 命令菜单」证据(实测 2026-11-11 真机帧,run
/// c859c47adb65 的同一 pane)。
///
/// 正文 `/model` 落地后,TUI 把命令菜单**重绘**出来:菜单里 `→ model`
/// 高亮,`secondary-model` 没有高亮。开 picker 的 Enter 必须基于**这一帧**
/// 发 —— 命令回显(旧帧)既证明不了 Enter 会落在哪条命令上,提交时还会被
/// 写闸按「屏幕已变」拒掉(`screen_changed_since_read`)。
pub(crate) const COMMAND_MENU: CommandMenuEvidence = CommandMenuEvidence {
    highlight: "→",
    command: "model",
};

/// `/effort` 的「/ 命令菜单」证据(**逐字段 opt-in**,实测 2026-11-11
/// 隔离探针:Kimi Code 2.5.3,52 列窄终端 + 已建立会话,隔离 HOME +
/// 本机回环 mock provider;正文落地后的那一帧):
///
/// ```text
/// │ > /effort                                      │
/// │   → effort      Switch thinking effort         │
/// ```
///
/// 与 `/model` 同形(唯一 `→` + 高亮行就是目标命令)→ 开 picker 的 Enter
/// 必须基于**证明菜单**的那一帧发:命令回显(旧帧)证明不了 Enter 会落在
/// 哪条命令上,真机上还会被写闸按「屏幕已变」拒掉。
pub(crate) const COMMAND_MENU_EFFORT: CommandMenuEvidence = CommandMenuEvidence {
    highlight: "→",
    command: "effort",
};

/// `/permission` 的「/ 命令菜单」证据(**逐字段 opt-in**,实测同上):
///
/// ```text
/// │ > /permission                                  │
/// │   → permission  Select permission mode         │
/// ```
pub(crate) const COMMAND_MENU_PERMISSION: CommandMenuEvidence = CommandMenuEvidence {
    highlight: "→",
    command: "permission",
};

/// Permission 三态 → `/permission` picker 的**行标签**(实测 Kimi Code
/// 2.5.0:picker 只有三行 `Always Ask` / `Ask When Needed` / `Never Ask`,
/// **没有 Plan**)。
///
/// 内部值是**状态栏规范化值**(manual / ask when needed / never ask),
/// 与行标签(显示名)不是同一个词 —— 见 [`apply_permission`] 的核验段。
const PERMISSION_LABELS: &[(&str, &str)] = &[
    ("manual", "Always Ask"),
    ("ask when needed", "Ask When Needed"),
    ("never ask", "Never Ask"),
];

/// Kimi Code 适配器。
pub(crate) struct KimiAdapter;

impl RuntimeAdapter for KimiAdapter {
    fn agent_id(&self) -> &str {
        "kimi-code"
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
        // Kimi 的 `/model` picker 在**窄终端**(桌面 PTY 52 列)下页脚被截断
        // (`Esc cancel` 不在屏上)→ 下界必须改用弹层底部分隔线,否则状态栏被
        // 圈进区域、目标行不再唯一(独立审查 I4:这是 Kimi 显式 opt-in)。
        separator_when_footer_missing: true,
        open: vec![RuntimeKey::Text("/model".into()), RuntimeKey::Enter],
        // session-only:Enter = 选中并写成默认模型(全局副作用),绝不用。
        commit: RuntimeKey::Alt('s'),
        labels: alias_candidates(alias, target),
        exclude: Vec::new(),
        focus_markers: FOCUS_MARKERS.to_vec(),
        evidence: MODEL_EVIDENCE,
        footer: FOOTER,
        // Kimi 的输入框提示符是 `│ >`,`❯` 只属于 picker → 可做独立证据。
        close_markers: FOCUS_MARKERS.to_vec(),
        // picker 支持「type to search」→ 目标在折叠区时可走过滤兜底。
        filterable: true,
        // 「/ 命令菜单」闸:开 picker 的 Enter 必须基于**一帧证明菜单**的
        // 新鲜画面(命令菜单是正文落地后**重绘**出来的)。
        command_menu: Some(COMMAND_MENU),
    }
}

/// `/model` picker:定位目标行 → 焦点导航 → `Alt+S`(仅当前会话)。
///
/// **目录解析失败即 unsupported,零写入**(2026-10-30 最终评审 IMPORTANT 2
/// 的补漏):解析失败时**不得**退回「按 slug / 完整别名模糊匹配」的旧口径
/// —— 那会命中**另一个 provider** 的同名模型行,把模型切错。所以失败
/// 必须在**开 picker 之前**就返回。会话层错误按共享分类保留瞬时失败与
/// 实例换代,不能折叠成数据层 unsupported。
fn apply_model(drv: &mut Driver, alias: &str) -> Result<(), FieldError> {
    let target = drv
        .session
        .model_target(alias)
        .map_err(|error| classify_session_error(&error))?;
    let spec = model_spec(alias, target.as_ref());
    focus_picker_row_with_content_wait(drv, &spec).inspect_err(|_| {
        crate::verify_trace::log_driver_gate("model_focus_failed");
    })?;
    let screen = drv.press(spec.commit.clone()).inspect_err(|_| {
        crate::verify_trace::log_driver_gate("model_commit_read_failed");
    })?;
    // 提交闭合:提交被忽略时 picker 还开着 → 不算生效(也不许让下一个
    // 字段往还开着的 picker 里打字)。
    if !drv.picker_closed_after_commit(&screen) {
        crate::verify_trace::log_driver_gate("model_commit_still_open");
        return Err(FieldError::verify_failed());
    }
    verify_model(drv, alias, target.as_ref())
}

/// 模型核验:**重开 `/model` picker**,看目标行是否带「当前」标记
/// (`← current`,实测 Kimi v2.4.0)。
///
/// 为什么不再拿状态栏比对(2026-10-30 最终评审 IMPORTANT 5):状态栏给
/// 的是**显示名** —— 用户给模型起了自定义显示名时,显示名既不含别名
/// 也不含模型 id,「拿别名去比状态栏」必然失败(明明选中了却报「未生
/// 效」)。picker 的「← current」是**行级**证据:它标的就是**那一行**
/// 被选中了,与显示名长什么样无关。屏幕右缘实测可把标记截成 `← cur...`
/// (Kimi 2.6.1,20 模型);只额外接受这个已知截断后缀落在行尾的形态。
fn verify_model(
    drv: &mut Driver,
    alias: &str,
    target: Option<&ModelTarget>,
) -> Result<(), FieldError> {
    let spec = model_spec(alias, target);
    let screen = drv
        .open_picker(
            &spec.open,
            spec.evidence,
            spec.footer,
            &spec.close_markers,
            spec.separator_when_footer_missing,
            spec.command_menu.as_ref(),
        )
        .inspect_err(|_| {
            crate::verify_trace::log_driver_gate("model_verify_open_failed");
        })?;
    drv.observe_picker_anchors(&screen);
    // 重开的 picker 同样是分几帧画:内容行后到时先等任意焦点行出现,
    // 再定位目标行(不能把半张弹层误报成目标缺失)。
    let screen = drv.wait_for_ready(&screen, |frame| picker_has_content_rows(frame, &spec))?;
    drv.observe_picker_anchors(&screen);
    let region = discover_region(
        &screen,
        spec.evidence,
        spec.footer,
        spec.separator_when_footer_missing,
    )
    .ok_or_else(|| {
        crate::verify_trace::log_driver_gate("model_verify_region_missing");
        FieldError::verify_failed()
    })?;
    let row = locate_row(&screen, &spec.labels, &spec.exclude, region).map_err(|_| {
        crate::verify_trace::log_driver_gate("model_verify_row_missing");
        FieldError::verify_failed()
    })?;
    let line = screen.lines().nth(row.index).unwrap_or_default();
    let marked = has_current_marker(line, CURRENT_MARKERS) || line.trim_end().ends_with("← cur...");
    // 关掉重开的 picker,并**证明**它真的关了(证明不了 → 字段失败,
    // 由收尾清理兜底,不许留一个没人管的 picker)。
    let screen = drv.press(RuntimeKey::Escape).inspect_err(|_| {
        crate::verify_trace::log_driver_gate("model_verify_close_read_failed");
    })?;
    if !drv.picker_closed_after_commit(&screen) {
        crate::verify_trace::log_driver_gate("model_verify_still_open");
        return Err(FieldError::verify_failed());
    }
    if marked {
        Ok(())
    } else {
        crate::verify_trace::log_driver_gate("model_current_marker_missing");
        Err(FieldError::verify_failed())
    }
}

/// `/effort` picker:左右切档 → `Alt+S`(仅当前会话)→ **重开 picker 核验**。
///
/// 实测(2.5.0):档位在同一行,当前档位带方括号
/// (`Off Minimal Low Medium [ High ] Xhigh Max`);页脚
/// `←→ switch · Enter select · Alt+S session-only · Esc cancel`。
/// 提交后由 [`verify_effort`] 重开 picker 读当前档位(不是状态栏)。
fn apply_effort(drv: &mut Driver, target: &str) -> Result<(), FieldError> {
    let open = vec![RuntimeKey::Text("/effort".into()), RuntimeKey::Enter];
    let screen = drv.open_picker(
        &open,
        EFFORT_EVIDENCE,
        FOOTER,
        &[],
        false,
        Some(&COMMAND_MENU_EFFORT),
    )?;
    // 真机(2026-11-11 桌面验收 run 0c32b1150cbd,52 列):弹层**分几帧**画
    // —— 标题/提示行先到,档位行后到。区域一旦可发现就继续 → 拿到**半张**
    // 弹层 → 档位行读不到 → 被判成「目标不在闭集」(unsupported)—— 那不是
    // 数据层结论,是原生还没画完。有界等内容就绪(只读,不发键)。
    let screen = drv.wait_for_ready(&screen, effort_content_ready)?;
    // 闭合证明的锚点(标题 / 独立证据)必须在**弹层画出来**的那一帧上观察。
    drv.observe_picker_anchors(&screen);
    let region = discover_region(&screen, EFFORT_EVIDENCE, FOOTER, false).ok_or_else(|| {
        // 零正文短码(与共享路径同款):现场一眼看出「区域没找到」。
        crate::verify_trace::log_driver_gate("driver_region_not_found");
        FieldError::verify_failed()
    })?;
    let row = effort_focus(&screen, region).ok_or_else(|| {
        // 零正文短码:档位行读不到(没画完 / 被截断)—— 上一轮真实 run 正是
        // 靠真机帧定位到「焦点落在被截断档位时右括号被切掉」。
        crate::verify_trace::log_driver_gate("driver_row_not_found");
        FieldError::verify_failed()
    })?;
    if !row.offers(target) {
        return Err(row.unreachable());
    }
    if row.current == target {
        // 已是目标档位 → 关掉 picker 并证明它关了。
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
        let row = effort_focus(&screen, region).ok_or_else(FieldError::verify_failed)?;
        if row.current == target {
            reached = true;
            break;
        }
        let Some(target_index) = row.order.iter().position(|level| level == target) else {
            return Err(row.unreachable());
        };
        let Some(current_index) = row.order.iter().position(|level| *level == row.current) else {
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
    let screen = drv.press(RuntimeKey::Alt('s'))?;
    if !drv.picker_closed_after_commit(&screen) {
        return Err(FieldError::verify_failed());
    }
    verify_effort(drv, target)
}

/// 提交后核验:**重开 `/effort` picker 读当前档位**(行级证据 `[ High ]`),
/// 并**证明**重开的 picker 真的关了。
///
/// 为什么不用状态栏(2026-11-06 隔离复核):Kimi Code 2.5.0 的 footer
/// **只在模型声明了思考能力时**才渲染 `thinking:` 段(实测:声明
/// `capabilities = ["tool_use","thinking"]` 的模型渲染 `thinking: high`,
/// 没声明的模型整段没有)—— 状态栏不是可靠的档位来源。picker 的当前
/// 档位(方括号)与模型能力无关,始终在;而且 picker 打开时光标落在
/// **当前会话档位**上(实测:提交 Max 后重开 → `[ Max ]`)。
///
/// 与模型字段同一纪律:核验看的是**行级**证据,不是显示名。
fn verify_effort(drv: &mut Driver, target: &str) -> Result<(), FieldError> {
    let open = vec![RuntimeKey::Text("/effort".into()), RuntimeKey::Enter];
    // 核验时的**重开**同样走「/ 命令菜单」闸:正文 `/effort` 落地后 TUI
    // 还是会把命令菜单重绘出来(同一形态),基于旧帧的 Enter 一样会被写闸
    // 拒掉。
    let screen = drv.open_picker(
        &open,
        EFFORT_EVIDENCE,
        FOOTER,
        &[],
        false,
        Some(&COMMAND_MENU_EFFORT),
    )?;
    // 同样等内容行就绪(弹层分几帧画,见 [`apply_effort`] 的说明)。
    let screen = drv.wait_for_ready(&screen, effort_content_ready)?;
    // 闭合证明的锚点在**弹层画出来**的那一帧上观察。
    drv.observe_picker_anchors(&screen);
    let region = discover_region(&screen, EFFORT_EVIDENCE, FOOTER, false).ok_or_else(|| {
        crate::verify_trace::log_driver_gate("driver_region_not_found");
        FieldError::verify_failed()
    })?;
    let level = effort_focus(&screen, region)
        .map(|row| row.current)
        .ok_or_else(|| {
            crate::verify_trace::log_driver_gate("driver_row_not_found");
            FieldError::verify_failed()
        })?;
    // 关掉重开的 picker,并**证明**它真的关了(证明不了 → 字段失败,
    // 由收尾清理兜底,不许留一个没人管的 picker)。
    let screen = drv.press(RuntimeKey::Escape)?;
    if !drv.picker_closed_after_commit(&screen) {
        return Err(FieldError::verify_failed());
    }
    if level == target {
        Ok(())
    } else {
        Err(FieldError::verify_failed())
    }
}

/// `/effort` 弹层的**内容就绪**判定:区域里出现**带方括号的档位行**。
///
/// 真机(2026-11-11 桌面验收 run 0c32b1150cbd,52 列):弹层分几帧画 ——
/// 标题/提示行先到,档位行后到。
fn effort_content_ready(screen: &str) -> bool {
    discover_region(screen, EFFORT_EVIDENCE, FOOTER, false)
        .and_then(|region| effort_focus(screen, region))
        .is_some()
}

/// Kimi Code 2.5.3 的 `/effort` 档位词表(实测帧:2.5.0 / 2.5.3 的
/// `Off Minimal Low Medium [ High ] Xhigh Max`;窄终端下同一行被**屏幕
/// 边缘**截成 `Off Low Medium [ High ] Xhi...`)。
///
/// 截断形态的解析**只**用这份词表 —— 见 [`resolve_effort_level`]。
const KIMI_EFFORT_LEVELS: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// 档位标签 → 已知档位。
///
/// - **普通形态**:必须在 [`KIMI_EFFORT_LEVELS`] 里(未知档位 → `None`);
/// - **截断形态**(窄终端的 `Xhi...`):省略号前缀必须在词表里**唯一**命中
///   一个档位 —— 命中 0 个或 ≥2 个 → `None`(未知 / 歧义 → fail-closed)。
///
/// 不做一般的 substring / 前缀猜测:只有**明确的省略号形态**才走解析,
/// 而且必须唯一命中 —— 宁可读不到,也不把「猜出来的档位」当成生效证据。
fn resolve_effort_level(token: &str) -> Option<&'static str> {
    let lower = token.trim().to_lowercase();
    if let Some(stem) = lower.strip_suffix("...") {
        if stem.is_empty() {
            return None;
        }
        let mut hits = KIMI_EFFORT_LEVELS
            .iter()
            .copied()
            .filter(|level| level.starts_with(stem));
        let hit = hits.next()?;
        if hits.next().is_some() {
            // 歧义:同一个前缀命中多个已知档位 → 不许猜。
            return None;
        }
        return Some(hit);
    }
    KIMI_EFFORT_LEVELS
        .iter()
        .copied()
        .find(|level| *level == lower)
}

/// `/effort` 档位行的解析结果。
struct EffortRow {
    /// 当前档位(方括号里的;截断形态按已知词表解析)。
    current: String,
    /// 档位顺序(升序;截断形态按已知词表解析)。
    order: Vec<String>,
    /// 行尾是否被屏幕边缘截断(有省略号形态)。
    ///
    /// 截断时**可见**档位不是全部:目标可能还在被截掉的那部分里 → 不得
    /// 据此报「目标不在闭集」(数据层结论)。
    truncated: bool,
}

impl EffortRow {
    /// 目标档位在**可见**档位里吗。
    fn offers(&self, target: &str) -> bool {
        self.order.iter().any(|level| level == target)
    }

    /// 「目标不可达」的分类:
    ///
    /// - 行**完整** → 可见档位就是全部 → 目标不在其中 = **数据层闭集外**
    ///   (unsupported,零写入);
    /// - 行**被截断** → 可见档位只是前缀 → 目标可能在被截掉的部分里 =
    ///   **原生读不到**(not_proven / verify_failed),不是数据层结论。
    fn unreachable(&self) -> FieldError {
        if self.truncated {
            FieldError::verify_failed()
        } else {
            FieldError::unsupported()
        }
    }
}

/// picker 里当前档位 + 档位顺序。
///
/// 实测画面(52 列窄终端,真机 2026-11-11 桌面验收 run 0c32b1150cbd):
///
/// ```text
///      Off      Low      Medium    [ High ]    Xhi...
/// ```
///
/// 当前档位在**方括号**里;行尾被屏幕边缘截断的那一档按
/// [`resolve_effort_level`] 解析(省略号前缀必须在已知词表里唯一命中)。
fn effort_focus(screen: &str, region: PickerRegion) -> Option<EffortRow> {
    let line = region.lines(screen).find(|(_, line)| line.contains('['))?.1;
    let open = line.find('[')?;
    // 当前档位:方括号里的文本。两种形态都要认:
    //
    // - **闭合**(`[ High ]`):取括号内文本;
    // - **被屏幕边缘截断**(真机 2026-11-11 桌面验收 run 8ce5410e3a4c,52 列:
    //   焦点落在被截断的那一档时,右括号被切掉 → `[ Xhi...`):取「[」之后
    //   到行尾的文本,**且必须是省略号形态** —— 非省略号 = 画面还没画完
    //   (例如 `[ High`),不许猜。
    //
    // 两种形态都必须**唯一**解析(见 [`resolve_effort_level`])—— 解析不了
    // = 证据不足(fail-closed),绝不按「前缀像不像」放行。
    let current = match line[open + 1..].find(']') {
        Some(offset) => resolve_effort_level(&line[open + 1..open + 1 + offset])?,
        None => {
            let tail = line[open + 1..].trim();
            if !tail.ends_with("...") {
                return None;
            }
            resolve_effort_level(tail)?
        }
    }
    .to_string();
    let tokens: Vec<String> = token_spans(line)
        .into_iter()
        .map(|(_, token)| token.to_lowercase())
        .filter(|token| token != "[" && token != "]")
        // 方括号是**标记**、不是标签的一部分:截断档位可能被渲染成
        // `[ Xhi...]`(右括号紧跟)或 `[ Xhi... ]`(带空格)—— 两种都要
        // 解析成同一个标签。
        .map(|token| token.trim_matches(['[', ']']).to_string())
        .filter(|token| !token.is_empty())
        .collect();
    // 行尾被屏幕边缘截断 → 可见档位只是前缀(最后一个 token 带省略号)。
    let truncated = tokens.last().is_some_and(|token| token.ends_with("..."));
    let order: Vec<String> = tokens
        .into_iter()
        .map(|token| match resolve_effort_level(&token) {
            Some(level) => level.to_string(),
            // 解析不了的 token 保持原样:它不匹配任何目标(目标都在词表里)。
            None => token,
        })
        .collect();
    Some(EffortRow {
        current,
        order,
        truncated,
    })
}

/// `/permission` picker:定位目标行 → Enter 提交 → 状态栏核验。
///
/// **提交键是 `Enter`**:实测 Kimi Code 2.5.0 的 `/permission` 页脚只有
/// `↑↓ navigate · Enter select · Esc cancel` —— **没有** `Alt+S session-only`
/// (那是 `/model` 与 `/effort` 才有的)。隔离环境三实例验收(2026-11-06)
/// 证明 Enter **只改当前会话**:A 实例的 footer badge 变了、同 HOME 的 B
/// 实例不变、全新默认 HOME 的 C 实例仍是默认、`config.toml` 里**没有**
/// 任何 Permission 写入(全局默认键是 `default_permission_mode`)。
///
/// **Plan 是当前状态时零按键**:Plan 不在 `/permission` 的三个选项里,
/// 擅自先退出 Plan 会改变用户的审批语义 —— 字段级 `unsupported`,
/// 连 picker 都不打开。
///
/// **当前模式读不出来时同样零按键**:读不到就不能证明「当前不在 Plan」
/// —— Kimi 的 `plan` 本身就是一种权限模式,改档等于把用户拽出 Plan。
/// 这种情况按「暂不可读」报 `verify_failed`(可重试),不是猜一个档位。
fn apply_permission(drv: &mut Driver, target: &str) -> Result<(), FieldError> {
    let status = drv.verified_status().inspect_err(|error| {
        crate::verify_trace::log_driver_gate("permission_baseline_status_failed");
        log_permission_error(error);
    })?;
    let Some(current) = status.permission.as_deref() else {
        crate::verify_trace::log_driver_gate("permission_baseline_unreadable");
        return Err(FieldError::verify_failed());
    };
    crate::verify_trace::log_driver_gate(permission_baseline_code(current));
    if current.eq_ignore_ascii_case("plan") {
        // 当前在 Plan:不擅自退出 Plan,零按键。
        crate::verify_trace::log_driver_gate("permission_baseline_plan");
        return Err(FieldError::unsupported());
    }
    let Some((_, label)) = PERMISSION_LABELS.iter().find(|(value, _)| *value == target) else {
        // 不在闭集里(例如 `plan`)→ 零按键。
        crate::verify_trace::log_driver_gate("permission_target_not_in_closed_set");
        return Err(FieldError::unsupported());
    };
    let spec = PickerSpec {
        // `/permission` picker 没有搜索框,页脚在实测宽度下完整 → 不 opt-in。
        separator_when_footer_missing: false,
        open: vec![RuntimeKey::Text("/permission".into()), RuntimeKey::Enter],
        commit: RuntimeKey::Enter,
        labels: vec![label.to_string()],
        exclude: Vec::new(),
        focus_markers: FOCUS_MARKERS.to_vec(),
        evidence: PERMISSION_EVIDENCE,
        footer: FOOTER,
        // Kimi 的输入框提示符是 `│ >`,`❯` 只属于 picker → 可做独立证据。
        close_markers: FOCUS_MARKERS.to_vec(),
        // 实测 2.5.0 的 `/permission` **没有搜索框**(标题 + 提示行 + 三行
        // 选项 + 说明行)→ 不做「输入过滤」兜底。
        filterable: false,
        // 「/ 命令菜单」闸(逐字段 opt-in):正文 `/permission` 落地后 TUI
        // 同样把命令菜单重绘出来(实测唯一高亮 `→ permission`)→ 开 picker
        // 的 Enter 必须基于**证明菜单**的那一帧发。
        command_menu: Some(COMMAND_MENU_PERMISSION),
    };
    focus_kimi_row(drv, &spec).inspect_err(|error| {
        crate::verify_trace::log_driver_gate("permission_focus_failed");
        log_permission_error(error);
    })?;
    let screen = drv.press(spec.commit.clone()).inspect_err(|error| {
        crate::verify_trace::log_driver_gate("permission_commit_read_failed");
        log_permission_error(error);
    })?;
    // 提交闭合:提交被忽略时 picker 还开着 → 不算生效(也不许让下一个
    // 字段往还开着的 picker 里打字)。
    if !drv.picker_closed_after_commit(&screen) {
        crate::verify_trace::log_driver_gate("permission_commit_still_open");
        return Err(FieldError::verify_failed());
    }
    crate::verify_trace::log_driver_gate("permission_commit_closed");
    // 核验:读**新鲜**状态栏,逐字匹配规范化目标。
    //
    // 规范化口径(实测 Kimi Code 2.5.0 footer):
    // - `Always Ask`(manual)**没有 badge** → 状态栏解析兜底成 `manual`;
    // - `Ask When Needed` badge → `ask when needed`;
    // - `Never Ask` badge → `never ask`。
    let observed = drv
        .verified_status()
        .inspect_err(|error| {
            crate::verify_trace::log_driver_gate("permission_verify_status_failed");
            log_permission_error(error);
        })?
        .permission;
    let Some(observed) = observed.as_deref() else {
        crate::verify_trace::log_driver_gate("permission_verify_unreadable");
        return Err(FieldError::verify_failed());
    };
    if status_matches(observed, target) {
        Ok(())
    } else {
        crate::verify_trace::log_driver_gate("permission_verify_mismatch");
        crate::verify_trace::log_driver_gate(permission_observed_code(observed));
        crate::verify_trace::log_driver_gate(permission_target_code(target));
        Err(FieldError::verify_failed())
    }
}

/// Permission 字段的闭集诊断短码(零正文):只把**已解析的权限值**归类为
/// 固定 token,绝不记录终端原文。
fn permission_normalized(value: &str) -> String {
    value.trim().to_ascii_lowercase().replace(['-', '_'], " ")
}

fn permission_baseline_code(value: &str) -> &'static str {
    match permission_normalized(value).as_str() {
        "manual" | "always ask" => "permission_baseline_manual",
        "ask when needed" => "permission_baseline_ask_when_needed",
        "never ask" => "permission_baseline_never_ask",
        "plan" => "permission_baseline_plan_mode",
        "auto" => "permission_baseline_auto",
        "yolo" => "permission_baseline_yolo",
        "swarm" => "permission_baseline_swarm",
        "tower" => "permission_baseline_tower",
        _ => "permission_baseline_other",
    }
}

fn permission_observed_code(value: &str) -> &'static str {
    match permission_normalized(value).as_str() {
        "manual" | "always ask" => "permission_verify_observed_manual",
        "ask when needed" => "permission_verify_observed_ask_when_needed",
        "never ask" => "permission_verify_observed_never_ask",
        "plan" => "permission_verify_observed_plan",
        "auto" => "permission_verify_observed_auto",
        "yolo" => "permission_verify_observed_yolo",
        "swarm" => "permission_verify_observed_swarm",
        "tower" => "permission_verify_observed_tower",
        _ => "permission_verify_observed_other",
    }
}

fn permission_target_code(target: &str) -> &'static str {
    match permission_normalized(target).as_str() {
        "manual" | "always ask" => "permission_target_manual",
        "ask when needed" => "permission_target_ask_when_needed",
        "never ask" => "permission_target_never_ask",
        "plan" => "permission_target_plan",
        _ => "permission_target_other",
    }
}

/// 字段错误类的闭集短码(零正文);与阶段码组合定位失败分支。
fn log_permission_error(error: &FieldError) {
    crate::verify_trace::log_driver_gate(match error.code {
        RUNTIME_ERR_INSTANCE_CHANGED => "permission_error_instance_changed",
        RUNTIME_ERR_UNSUPPORTED => "permission_error_unsupported",
        RUNTIME_ERR_VERIFY_FAILED => "permission_error_verify_failed",
        _ => "permission_error_other",
    });
}

/// Kimi 局部:开 picker → **等内容行就绪** → 定位目标行 → 焦点导航。
///
/// 与共享的 [`focus_picker_row`] 的差别**逐条**列明:
/// 1. 在定位目标行之前**等弹层把内容行画出来**(共享路径没有这道等待);
/// 2. 「区域 / 目标行读不到」的分类是 `verify_failed`(not_proven)而不是
///    `unsupported` —— 「原生还没画完 / 读不到」不是数据层闭集结论;
/// 3. 共享路径的护栏**全部保留**:焦点标记为空的硬前提(见下)、过滤兜底
///    (Kimi permission 的 `filterable = false`,不走该分支)、以及
///    `driver_region_not_found` / `driver_row_not_found` 两个零正文短码。
///
/// 真机(2026-11-11 桌面验收 run 0c32b1150cbd,52 列):Kimi 的 TUI **分几帧**
/// 画弹层 —— 标题/提示行先到,**选项行后到**。区域一旦可发现就继续 → 拿到
/// **半张**弹层 → 目标行读不到 → 被判成「这个 picker 没有这个目标」
/// (unsupported)—— 那不是数据层结论,是原生还没画完。
///
/// 纪律:有界等待、只读(不重复打开命令、不重复正文)、证明不了就
/// fail-closed(零写入),并且**不**误报成数据层 unsupported。
///
/// 共享的 `open_picker` / `navigate_to_target` 判定**未改**;`focus_picker_row`
/// 只新增可选的内容就绪等待(Kimi 模型用),权限路径仍走本函数。
fn focus_kimi_row(drv: &mut Driver, spec: &PickerSpec) -> Result<(), FieldError> {
    // 焦点标记是**硬前提**(与共享的 `focus_picker_row` 同款):焦点无法用
    // 纯文本表达 → **连 picker 都不开**(零写入,字段级 unsupported)。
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
    // 闭合证明的锚点先记一帧(区域帧上就有标题与页脚);内容就绪后再记一帧。
    drv.observe_picker_anchors(&screen);
    // 等内容行就绪(有界、只读)。
    let screen = drv.wait_for_ready(&screen, |frame| kimi_row_present(frame, spec))?;
    // 闭合证明的锚点在**弹层画出来**的那一帧上观察。
    drv.observe_picker_anchors(&screen);
    let region = discover_region(
        &screen,
        spec.evidence,
        spec.footer,
        spec.separator_when_footer_missing,
    )
    .ok_or_else(|| {
        // 零正文短码(与共享路径同款):现场一眼看出「区域没找到」。
        crate::verify_trace::log_driver_gate("driver_region_not_found");
        FieldError::verify_failed()
    })?;
    // 目标行读不到 / 不唯一 = **原生读不到**(not_proven,零写入)—— 不是
    // 数据层闭集结论。
    locate_row(&screen, &spec.labels, &spec.exclude, region).map_err(|_| {
        // 零正文短码(与共享路径同款):上一轮真实 run 正是靠它定位到
        // 「弹层只画了一半」。
        crate::verify_trace::log_driver_gate("driver_row_not_found");
        FieldError::verify_failed()
    })?;
    // 焦点导航:逐帧重定位 + 逐字比对焦点行(共享实现)。
    navigate_to_target(drv, spec, &screen)?;
    Ok(())
}

/// 弹层的**内容行**是否已经画出来(目标行在区域里且唯一)。
fn kimi_row_present(screen: &str, spec: &PickerSpec) -> bool {
    let Some(region) = discover_region(
        screen,
        spec.evidence,
        spec.footer,
        spec.separator_when_footer_missing,
    ) else {
        return false;
    };
    locate_row(screen, &spec.labels, &spec.exclude, region).is_ok()
}
