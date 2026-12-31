//! Codex 原生运行时适配器(2026-10-29,spec §6.3)。
//!
//! **模型字段(2026-11-06,codex-cli 0.166.0 隔离环境实测后放开)**:
//!
//! - 生效路径是**当前会话直参** `/model <已校验的 kaya/<slug> 别名>`
//!   (官方文档同款形式),不是 picker 导航。实测转写:
//!   `• Model changed to kaya/live-b medium for this session only`;
//! - 核验优先读**新鲜 `/status`**:`Model:` 行必须逐字等于目录里的完整行
//!   锚点(`provider 名 (模型 id)`);不足时重开 `/model` picker,读**目标行**
//!   的当前标记 `(current)`(实测 picker 标题 `Select Model and Effort`,
//!   页脚 `enter select · esc back`);
//! - 命令回显与历史 transcript **都不是证据**。
//!
//! **思考强度字段(2026-11-06,codex-cli 0.166.0 隔离环境实测后放开)**:
//!
//! - 生效路径是**当前会话直参** `/model --reasoning=<档位>`(官方同款
//!   形式):`• Model changed to kaya/live-a high for this session only` ——
//!   **模型不变**,只有 reasoning effort 变(实测 `/status` 的 `Model:`
//!   行仍是同一个锚点,只有尾部 `(reasoning …)` 变了);
//! - 核验读**新鲜 `/status`** 的 `(reasoning <档位>, …)` 后缀;该版本不
//!   展示时才重开 `/model` picker 读当前档位标记;
//! - 目标受**两道闸**约束:数据层声明的 Codex 闭集(闭集外 → 零写入的
//!   字段级 unsupported)与**当前模型的目录能力**(codex 自己拒不支持的
//!   档位:`■ Reasoning level 'minimal' is unavailable for kaya/live-a.
//!   Available: low, medium, high, xhigh.` → 字段级 unsupported,
//!   **绝不替换成别的档位**)。
//!
//! **Permission 字段(2026-11-09,codex-cli 0.167.0 隔离环境实测)**:
//!
//! - `auto` 只映射到 `/permissions :workspace --reviewer=user`，`read only`
//!   只映射到 `/permissions :read-only`；两条都是编译期闭集命令。
//! - 启动前的 legacy picker 不再用于提交：非 Windows legacy 列表过滤
//!   Read Only，legacy auto 经 `UpdateApprovalsReviewer` 写全局 reviewer；
//!   直参后的服务发现 picker 可用于 Read Only 只读核验。
//! - 直参走 thread-scoped 更新；真机新鲜 `/status` 分别读到
//!   `Workspace (Ask for approval)` 与 `Read Only (Ask for approval)`，
//!   `config.toml` 逐字不变。状态不足时才重开 picker 做只读核验。
//!
//! 模型与思考字段的证据来自 codex-cli 0.166.0 / 0.167.0 隔离会话：
//! `/model <别名>` 与 `/model --reasoning=<档位>` 都有 session-only 转写，
//! picker 当前标记及新鲜 `/status` 输出块也已复核。
//!
//! 核验(CRITICAL 3):**只认新鲜的状态证据** —— 屏幕上出现同样的文字
//! 不算证据(那可能是输入回显或历史回放)。watcher 的 codex status_patterns
//! 目前只解析 model → **思考档位不走状态栏**,读的是 `/status` 输出块里
//! 的 reasoning 后缀;Permission 同理不在状态栏里 → 读 `/status` 输出块
//! 的 `Permissions:` 行(见 [`apply_permission`])。
//!
//! **闭合证明的正向锚点(fix round 4)**:codex 弹层的焦点标记(`❯`/`▸`)
//! 只来自二进制静态推断,**没在真机上确认过** —— 拿它当唯一的独立证据
//! 会「fail open」:弹层用另一种标记时,「声明的字形不在屏上」什么都没
//! 证明,弹层还开着却被判成关了,下一个字段的 Enter 会把**别的行**提交
//! 上去。所以闭合证明额外用弹层的**原生标题**(`Select Model and Effort` /
//! `Update Model Permissions`)作正向锚点:标题在 = 弹层在。标题对不上
//! 时字段级 `unsupported`(不提交),而不是靠猜。
//!
//! 2026-11-06 补充:真机实测 codex 的焦点标记是 `›`(U+203A),而
//! **composer 提示符也是 `›`** —— 所以焦点标记不能当「弹层还开着」的
//! 判据;模型字段的 picker 兜底改用原生页脚(`enter select · esc back`)
//! 作独立证据。Permission 只读核验 picker 同样以标题与页脚圈定区域，
//! 不在区域外寻找当前项；提交本身不经过这个 picker。

use kaya_core::agents::runtime_config::{
    ModelTarget, RuntimeCapabilityEvidence, RuntimeConfigField, RuntimeConfigOutcome,
    RuntimeConfigPatch, RUNTIME_MODEL_ALIAS_MAX_BYTES,
};

use super::{
    apply_in_order, classify_session_error, discover_region, has_current_marker,
    is_safe_picker_label, locate_row, status_matches, token_contains, Driver, FieldError,
    PickerRegion, RuntimeAdapter, RuntimeKey, RuntimeSession,
};

/// `/model` picker 的**原生标题**(实测 codex-cli 0.166.0:`Select Model and
/// Effort`)。
///
/// 用**精确标题**而不是前缀:区域发现取证据行的**最早**出现位置,前缀
/// 「Select Model」会命中标题之前的同形文字,把区域起点拉到 transcript 里
/// 去。标题漂移 → 字段级 unsupported(fail-closed),不猜。
const MODEL_PICKER_EVIDENCE: &[&str] = &["Select Model and Effort"];

/// `/permissions` picker 的**原生标题**(实测 codex-cli 0.166.0:
/// `Update Model Permissions`)。
const PERMISSION_EVIDENCE: &[&str] = &["Update Model Permissions"];
/// `/permissions` picker 的**原生页脚**(实测 codex-cli 0.166.0:
/// `enter select · esc back`)。
///
/// 与 `/model` picker 同款页脚 —— 它是 picker 的**独立**证据(焦点标记
/// `›` 与 composer 提示符同形,不能当闭合证据)。
const PERMISSION_FOOTER: &[&str] = &["enter select · esc back"];
/// 只读核验 picker 里「当前 preset」的标记。
const PERMISSION_CURRENT_MARKERS: &[&str] = &["(current)"];

/// 等弹层渲染完的**有界**尝试次数。
///
/// 每次尝试最多花一个单步时限(2s);单字段总时长(30s)仍然兜底。
const PERMISSION_RENDER_ATTEMPTS: usize = 5;

/// `/model` picker 的原生页脚(实测 codex-cli 0.166.0:`enter select · esc back`)。
///
/// 这是 picker 的**独立**证据:codex 的 composer 提示符也是 `›`,与 picker
/// 的焦点标记同形,所以**不能**拿焦点标记当「弹层还开着」的判据 —— 页脚
/// 才是。
const MODEL_PICKER_FOOTER: &[&str] = &["enter select · esc back"];
/// `/model` picker 里「当前模型」的标记(实测 codex-cli 0.166.0:当前行带
/// `(current)`,例如 `› 2. live-b (current)  live-b (via Kaya)`)。
const MODEL_CURRENT_MARKERS: &[&str] = &["(current)"];

/// 行首的焦点标记 —— **只做形状识别**,不作闭合证据。
///
/// 真机实测 codex 用 `›`(U+203A);`❯`/`▸` 是二进制静态推断的形态。
/// 识别模型行(`N.` 序号)前必须先**剥掉**它:`› 2. <锚点>` 这种行不剥
/// 标记就看不出序号 —— 含档位词的模型行会被误当档位行。
const ROW_FOCUS_MARKERS: &[&str] = &["›", "❯", "▸"];

/// codex 拒绝当前模型不支持的档位时的**原生文案**(实测 codex-cli
/// 0.166.0):
///
/// ```text
/// ■ Reasoning level 'minimal' is unavailable for kaya/live-a. Available: low, medium, high, xhigh.
/// ```
///
/// 这条文案里带 codex **自己**声明的可用档位清单 —— 它就是「当前模型的
/// 目录能力」的权威来源(比我们的闭集更贴近被测方)。
const EFFORT_UNAVAILABLE_MARK: &str = "is unavailable for";

/// Permission 枚举 → `/permissions` picker 的**目标行标签**。
///
/// **只两个值**(数据层 `runtime_field_options.json` 的 codex 行 —— 与前端
/// 读**同一份文件**):`auto` / `read only`。不开放任意 profile id /
/// approval policy / reviewer / 自由文本参数。
///
/// 标签取自**上游 codex 源码**(openai/codex
/// `codex-rs/utils/approval-presets/src/lib.rs` +
/// `codex-rs/tui/src/chatwidget/permissions_menu.rs`):picker 行与
/// **approval preset id** 一一对应,上游的渲染规则是
///
/// ```text
/// match (preset.id, approvals_reviewer) {
///     ("auto", ApprovalsReviewer::AutoReview) => "Approve for me",
///     ("auto", ApprovalsReviewer::User)      => "Ask for approval",
///     _                                       => preset.label,   // "Read Only" / "Full Access"
/// }
/// ```
///
/// ⇒ 内部 `auto` ≡ codex preset `auto`(reviewer=user)≡ 标签
/// `Ask for approval`;内部 `read only` ≡ codex preset `read-only` ≡ 标签
/// `Read Only`。
///
/// **标签必须逐字匹配**:上游把 preset `auto` 渲染成**两行**(reviewer=user
/// 与 reviewer=auto_review 各一行)—— 用「包含 auto/read only 之类」的
/// 模糊匹配会命中 `Approve for me`,那是**另一个 reviewer**,不是我们要的
/// preset。
const PERMISSION_LABELS: &[(&str, &str)] =
    &[("auto", "Ask for approval"), ("read only", "Read Only")];

/// Permission 枚举 → **新鲜 `/status`** 的 `Permissions:` 期望值。
///
/// 实测 codex-cli 0.167.0(隔离环境,`/status` 输出块):
///
/// ```text
///   Permissions:         Workspace (Ask for approval)   ← preset auto(reviewer=user)
///   Permissions:         Read Only (Ask for approval)    ← preset read-only
/// ```
///
/// 形态是 `<profile 展示名> (<审批策略展示名>)`。上游
/// `codex-rs/tui/src/status/card.rs` 的渲染规则:`approval_policy ==
/// OnRequest` 时按 reviewer 渲染 `Ask for approval` / `Approve for me`,
/// 否则渲染策略原名(默认的 `granular`)。
///
/// **逐字相等**才算生效:两个 preset 的 profile 部分(`Workspace` /
/// `Read Only`)不同,所以这个值**唯一**映射到目标 preset。
const PERMISSION_STATUS_VALUES: &[(&str, &str)] = &[
    ("auto", "Workspace (Ask for approval)"),
    ("read only", "Read Only (Ask for approval)"),
];
/// Codex 适配器。
pub(crate) struct CodexAdapter;

impl RuntimeAdapter for CodexAdapter {
    fn agent_id(&self) -> &str {
        "codex"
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

/// 发一条命令(正文 + Enter),读回执行后的画面。
///
/// 只发**结构化**按键(正文是已经在目录里复核过的别名),不发任意字节流。
fn run_command(drv: &mut Driver, command: &str) -> Result<(), FieldError> {
    drv.press(RuntimeKey::Text(command.to_string()))?;
    drv.press(RuntimeKey::Enter)?;
    Ok(())
}

/// 模型切换:**当前会话直参** `/model <已校验的 kaya/<slug> 别名>`。
///
/// 实测 codex-cli 0.166.0(2026-11-06 隔离环境):
///
/// ```text
/// › /model kaya/live-b
/// • Model changed to kaya/live-b medium for this session only
/// ```
///
/// - **只发别名**:裸 model id / slug / 显示名都不发 —— 网关按
///   `kaya/<别名>` 路由,裸名会被 400;显示名不带 provider 维度,会命中
///   别的 provider 的同名模型。
/// - **目录解析失败即零写入**:别名不在本机模型库里(读不到 / 库损坏 /
///   别名已删)→ 字段级 `unsupported`,一个键都不发。
/// - **别名必须是安全文本**(见 `apply_model` 里的闸):别名会被原样打进
///   codex 的 composer(`/model <别名>`)—— slug 虽由服务端派生(小写 + 折
///   `-`),但**显式设定**的 slug 会绕过派生规则;控制字符 / 不可见双向
///   字符原样打进去等于给 TUI 一个注入口。
/// - 提交后**必须**拿到新鲜证据才敢报 applied(见 [`verify_model`)。
fn apply_model(drv: &mut Driver, alias: &str) -> Result<(), FieldError> {
    // 目录解析的**外层**错误不是数据层结论(2026-11-14 #185,与 opencode
    // 61adb1ea 同型):读闸竞争 / 采样超时的 `runtime_session_unavailable:*`
    // 是瞬时、可重试的 `verify_failed`;`runtime_session_gone:*` /
    // `agent_runtime_instance_changed` 是实例换代。只有数据层明确证明目标
    // 不可用(`agent_runtime_unsupported`:库读不到 / 库损坏 / 别名不在库里 /
    // 锚点冲突)才报 unsupported。blanket 映射会把一次可重试的读缺口写成
    // 「不支持」,把生产缺陷藏起来。
    let target = drv
        .session
        .model_target(alias)
        .map_err(|error| classify_session_error(&error))?;
    let target = target.ok_or_else(FieldError::unsupported)?;
    // **生成命令之前**的安全闸:别名会被原样打进 codex 的 composer
    // (`/model <别名>`)—— slug 虽由服务端派生(小写 + 折 `-`),但**显式
    // 设定**的 slug 会绕过派生规则,控制字符 / 不可见双向字符原样打进去
    // 等于给 TUI 一个注入口。与 picker 候选标签同一道判定
    // (`is_safe_picker_label`):不安全即字段级 unsupported、**零写入**。
    if !is_safe_picker_label(alias) {
        return Err(FieldError::unsupported());
    }
    // isolated-test 验收标记:Codex 的模型切换是**当前会话直参**
    // (`/model <别名>`),生产路径**不开 picker**(核验走新鲜 `/status` 的
    // 完整行锚点,不足时才重开 picker 兜底)—— 但它同样是真实的原生交互
    // 序列,必须留下与 picker 路径同款的零正文标记,否则桌面验收无法用
    // 同一套证据口径区分「原生序列真的发生过」与「凭空报 applied」。
    crate::verify_trace::log_open_sequence();
    run_command(drv, &format!("/model {alias}"))?;
    verify_model(drv, &target)
}

/// 模型核验:优先**新鲜 `/status`**,不足时重开 `/model` picker 读当前行标记。
///
/// 两条路都必须是**无歧义**的:
/// - `/status` 的 `Model:` 行必须**逐字等于目录里的完整行锚点**
///   (`provider 名 (模型 id)`)—— 裸 model id / slug / 单独显示名都不算
///   目标(跨 provider 歧义);
/// - picker 兜底读**目标行的当前标记**(`(current)`),不是整屏找文字。
///
/// 命令回显与历史 transcript **都不算证据**:屏上出现同样的字串可能只是
/// 输入回显或旧记录。
fn verify_model(drv: &mut Driver, target: &ModelTarget) -> Result<(), FieldError> {
    if verify_model_by_status(drv, target).is_ok() {
        return Ok(());
    }
    verify_model_by_picker(drv, target)
}

/// `/status` 里的模型 / provider / reasoning / permission 证据。
struct CodexStatusEvidence {
    /// `Model:` 行的值(去掉 `(reasoning …, summaries …)` 后缀)。
    model: String,
    /// `Model:` 行尾部 `(reasoning <档位>, …)` 里的档位。
    ///
    /// `None` = 该版本的 `/status` 不展示 reasoning(此时核验只能走
    /// picker 兜底)。
    reasoning: Option<String>,
    /// `Permissions:` 行的值(实测形态:`Workspace (Ask for approval)`)。
    ///
    /// `None` = 该版本的 `/status` 不展示权限段(此时核验只能走 picker
    /// 兜底)。
    permissions: Option<String>,
    /// `Model provider:` 行的值(缺失 = None)。
    ///
    /// **只作诊断,不参与判定**:生产上 codex 只连一个网关 provider
    /// (`kaya`),它不携带模型库那一维的 provider —— 拿它跟目录行比永远
    /// 不相等。消歧靠的是模型值本身就是**完整行锚点**
    /// (`provider 名 (模型 id)`)。
    #[allow(dead_code)]
    provider: Option<String>,
}

/// 新鲜 `/status` 证据:读**最后一块** `/status` 输出。
///
/// - 必须有逐字的 `/status` 回显行 —— 没有它就没有「这一块是命令产物」
///   的证据;
/// - 只看**它之后**的 `Model:` / `Model provider:` / `Permissions:` 行 ——
///   历史块不算;
/// - composer 里那条 `› /status`(输入回显)不是回显行(多了提示符)。
fn last_status_evidence(screen: &str) -> Option<CodexStatusEvidence> {
    let lines: Vec<&str> = screen.lines().collect();
    let echo = lines.iter().rposition(|line| line.trim() == "/status")?;
    let mut model = None;
    let mut reasoning = None;
    let mut provider = None;
    let mut permissions = None;
    for (index, line) in lines.iter().enumerate().skip(echo + 1) {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Model provider:") {
            provider = Some(rest.trim().to_string());
        } else if let Some(rest) = trimmed.strip_prefix("Model:") {
            let raw = rest.trim();
            reasoning = reasoning_level(raw).or_else(|| {
                // 真机窄终端会把 `(reasoning …)` 折到 `Model:` 行的**下一行**
                // (0.167.1 实测,run 631e8e3a1829:`Model:` 行只有锚点,
                // 后缀整段折行)→ 下一行以 `(reasoning ` 开头时从那一行取。
                // 其它行(含锚点本身以 `)` 结尾的情形)不获得后缀豁免。
                let next = lines.get(index + 1)?.trim();
                if next.starts_with("(reasoning ") {
                    reasoning_level(next)
                } else {
                    None
                }
            });
            model = Some(strip_reasoning_suffix(raw));
        } else if let Some(rest) = trimmed.strip_prefix("Permissions:") {
            permissions = Some(rest.trim().to_string());
        }
    }
    Some(CodexStatusEvidence {
        model: model?,
        reasoning,
        permissions,
        provider,
    })
}

/// `Model:` 值尾部 `(reasoning <档位>, summaries …)` 里的档位。
///
/// **只认 `(reasoning ` 开头的那一段**:完整行锚点本身可能以 `)` 结尾
/// (例如 `provider 名 (模型 id)`),无脑剥最后一对括号会把锚点削掉。
///
/// 该版本不展示 reasoning → `None`。
fn reasoning_level(value: &str) -> Option<String> {
    let trimmed = value.trim();
    let index = trimmed.find("(reasoning ")?;
    let rest = &trimmed[index + "(reasoning ".len()..];
    let end = rest.find(',').or_else(|| rest.find(')'))?;
    let level = rest[..end].trim();
    if level.is_empty() {
        None
    } else {
        Some(level.to_string())
    }
}

/// 去掉 `/status` 的 `Model:` 值尾部的 `(reasoning …, summaries …)`。
///
/// **只认 `(reasoning ` 开头的那一段**:完整行锚点本身可能以 `)` 结尾
/// (例如 `provider 名 (模型 id)`),无脑剥最后一对括号会把锚点削掉。
fn strip_reasoning_suffix(value: &str) -> String {
    let trimmed = value.trim();
    if !trimmed.ends_with(')') {
        return trimmed.to_string();
    }
    match trimmed.find("(reasoning ") {
        Some(index) => trimmed[..index].trim().to_string(),
        None => trimmed.to_string(),
    }
}

/// 画面里所有 `/status` 块的模型值(用于「新鲜性」判定)。
fn status_model_values(screen: &str) -> Vec<String> {
    screen
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            trimmed
                .strip_prefix("Model:")
                .map(|rest| strip_reasoning_suffix(rest.trim()))
        })
        .filter(|value| !value.is_empty())
        .collect()
}

/// 新鲜 `/status` 核验。
///
/// **新鲜性**靠「变更前的画面里没有过这个模型值」判定:变更前读一屏当
/// 基线,命令之后再读一屏 —— 新块里的模型值必须**没在**基线里出现过,
/// 否则读到的是历史块(陈旧证据),不得算生效。
///
/// 注:codex 的 `/status` 也显示 `Model provider:`,但生产上 codex 只连
/// 一个网关 provider(`kaya`),它**不携带**模型库那一维的 provider ——
/// 所以消歧靠的是模型值本身就是**完整行锚点**(`provider 名 (模型 id)`),
/// 而不是 provider 行。
fn verify_model_by_status(drv: &mut Driver, target: &ModelTarget) -> Result<(), FieldError> {
    // 基线读屏同样受单字段预算约束:预算用尽 = 读不到基线 = 不得核验。
    if drv.field_remaining().is_zero() {
        return Err(FieldError::verify_failed());
    }
    let before = drv
        .session
        .read_screen()
        .map_err(|error| classify_session_error(&error))?;
    let known = status_model_values(&before);
    drv.press(RuntimeKey::Text("/status".into()))?;
    let screen = drv.press(RuntimeKey::Enter)?;
    let evidence = last_status_evidence(&screen).ok_or_else(FieldError::verify_failed)?;
    if known.contains(&evidence.model) {
        // 这块 `/status` 的模型值在变更前就出现过 → 读到的是历史块。
        return Err(FieldError::verify_failed());
    }
    if evidence.model != target.display {
        return Err(FieldError::verify_failed());
    }
    Ok(())
}

/// picker 兜底:重开 `/model`,读**目标行**的当前标记,再证明 picker 关了。
///
/// 行级证据(不是整屏找文字):目标行 = 完整行锚点所在的那一行,且该行
/// 带 `(current)`。
///
/// 实测 codex-cli 0.166.0 的行形态(隔离环境真实帧,最终 donor/锚点 fixture):
///
/// ```text
///   1. isolated mock (live-a)            isolated mock (live-a) (via Kaya)
/// › 2. isolated mock (live-b) (current)  isolated mock (live-b) (via Kaya)
/// ```
///
/// ⇒ 完整行锚点(`provider 名 (模型 id)`)**确实**在行里(显示名 + 描述各一次),
/// 当前标记 `(current)` 夹在显示名与描述之间 —— 行级判定即可,不必猜位置。
///
/// **新鲜性**:目标行必须**没在**打开 picker 之前那一屏里出现过 —— 否则
/// 读到的是上一次打开 picker 时的旧渲染,不是本次新产生的当前项。
fn verify_model_by_picker(drv: &mut Driver, target: &ModelTarget) -> Result<(), FieldError> {
    // 基线:打开核验 picker **之前**的屏幕(受单字段预算约束)。
    if drv.field_remaining().is_zero() {
        return Err(FieldError::verify_failed());
    }
    let baseline = drv
        .session
        .read_screen()
        .map_err(|error| classify_session_error(&error))?;
    let baseline_lines: Vec<&str> = baseline.lines().map(|line| line.trim()).collect();
    let labels = vec![target.display.clone()];
    let screen = drv.open_picker(
        &[RuntimeKey::Text("/model".into()), RuntimeKey::Enter],
        MODEL_PICKER_EVIDENCE,
        MODEL_PICKER_FOOTER,
        &[],
        false,
        None,
    )?;
    drv.observe_picker_anchors(&screen);
    // 区域取**最后一次**标题渲染(见 [`discover_last_picker_region`])——
    // 屏上若留着旧 picker 渲染,共享的「取最早」口径会认到旧的。
    let region = discover_last_picker_region(&screen, MODEL_PICKER_EVIDENCE, MODEL_PICKER_FOOTER)
        .ok_or_else(FieldError::verify_failed)?;
    let row = locate_row(&screen, &labels, &[], region).map_err(|_| FieldError::verify_failed())?;
    let line = screen.lines().nth(row.index).unwrap_or_default();
    let marked = has_current_marker(line, MODEL_CURRENT_MARKERS);
    // 关掉重开的 picker,并**证明**它真的关了(证明不了 → 字段失败,
    // 由收尾清理兜底,不许留一个没人管的 picker)。
    let screen = drv.press(RuntimeKey::Escape)?;
    if !drv.picker_closed_after_commit(&screen) {
        return Err(FieldError::verify_failed());
    }
    // 新鲜性:目标行逐字出现在基线里 → 这一行不是本次新产生的(是上一次
    // 打开 picker 时的旧渲染)→ 不算生效证据。
    if baseline_lines.contains(&line.trim()) {
        return Err(FieldError::verify_failed());
    }
    if marked {
        Ok(())
    } else {
        Err(FieldError::verify_failed())
    }
}

/// Codex 局部 picker 区域发现:**取最后一次**标题渲染。
///
/// 共享的 [`discover_region`] 取**最早**的那次命中 —— 屏上若还留着旧
/// picker 渲染(回放 / 回显),它会把区域起点拉到旧渲染上,于是「目标行带
/// `(current)`」可能来自**上一次**打开的 picker。这里只在 Codex 局部取
/// **最后一次**(最新渲染在屏的下方),**不改**共享实现(Claude / Kimi 的
/// 行为不受影响)。
///
/// 做法:切出「最后一次标题」之后的片段,交给共享的区域发现算下界 ——
/// 共享逻辑(页脚下界 / 分隔线兜底)原样复用,只是起点固定在最后一次标题。
fn discover_last_picker_region(
    screen: &str,
    evidence: &[&str],
    footer: &[&str],
) -> Option<PickerRegion> {
    let lines: Vec<&str> = screen.lines().collect();
    let title = lines.iter().rposition(|line| {
        evidence
            .iter()
            .any(|needle| line.to_lowercase().contains(&needle.to_lowercase()))
    })?;
    let slice = lines[title..].join("\n");
    let region = discover_region(&slice, evidence, footer, false)?;
    Some(PickerRegion {
        start: title + region.start,
        end: title + region.end,
    })
}

/// 思考强度:**当前会话直参** `/model --reasoning=<档位>`。
///
/// 实测 codex-cli 0.166.0(2026-11-06 隔离环境):
///
/// ```text
/// › /model --reasoning=high
/// • Model changed to kaya/live-a high for this session only
/// ```
///
/// - **模型不变**:这条命令只改 reasoning effort(实测 `/status` 的
///   `Model:` 行仍是同一个锚点,只有尾部的 `(reasoning …)` 变了)——
///   与模型字段的 `/model <别名>` 是两条**不同**的命令,绝不混用;
/// - **闭集闸(零写入)**:目标必须落在 Codex 声明的思考档位闭集里
///   (数据层 `runtime_field_options.json`,与前端读同一份文件);闭集外
///   → 字段级 `unsupported`,**一个键都不发**;
/// - **模型目录能力**:codex 自己会拒当前模型不支持的档位
///   (`■ Reasoning level 'minimal' is unavailable for kaya/live-a.
///   Available: low, medium, high, xhigh.`)→ 字段级 `unsupported`,
///   **绝不替换成别的档位**。
fn apply_effort(drv: &mut Driver, target: &str) -> Result<(), FieldError> {
    let target = target.trim().to_lowercase();
    if !codex_effort_levels().contains(&target.as_str()) {
        return Err(FieldError::unsupported());
    }
    // 基线:拒绝文案的新鲜性判定需要「命令之前」那一屏。
    let baseline = read_baseline(drv)?;
    // isolated-test 验收标记:Codex 的思考强度是**当前会话直参**
    // (`/model --reasoning=<档位>`),生产路径**不开 picker**(核验走新鲜
    // `/status` 的 reasoning 后缀,不足时才重开 picker 兜底)—— 但它同样
    // 是真实的原生交互序列,必须留下与 picker 路径同款的零正文标记,否则
    // 桌面验收无法用同一套证据口径区分「原生序列真的发生过」与「凭空报
    // applied」。标记落在**命令之前**:闭集闸已过、接下来确实要发键。
    // 标记只证明交互**尝试**,不证明 applied。
    crate::verify_trace::log_open_sequence();
    drv.press(RuntimeKey::Text(format!("/model --reasoning={target}")))?;
    let screen = drv.press(RuntimeKey::Enter)?;
    // codex 自己说这个档位当前模型不支持 → 字段级 unsupported(不替换)。
    if effort_refusal_count(&screen, &target) > effort_refusal_count(&baseline, &target) {
        return Err(
            match effort_capability_evidence(&baseline, &screen, &target) {
                Some(evidence) => FieldError::unsupported_with_evidence(evidence),
                None => FieldError::unsupported(),
            },
        );
    }
    verify_thinking(drv, &target)
}

/// Codex 声明的思考档位闭集(数据层 `runtime_field_options.json` 的
/// codex 行 —— 与前端读**同一份文件**,不另立一张表)。
fn codex_effort_levels() -> &'static [&'static str] {
    const EMPTY: &[&str] = &[];
    kaya_core::agents::runtime_config::runtime_field_options("codex")
        .map(|options| options.thinking)
        .unwrap_or(EMPTY)
}

/// 读一屏当基线(受单字段预算约束)。
fn read_baseline(drv: &mut Driver) -> Result<String, FieldError> {
    if drv.field_remaining().is_zero() {
        return Err(FieldError::verify_failed());
    }
    drv.session
        .read_screen()
        .map_err(|error| classify_session_error(&error))
}

/// codex 的拒绝行数(目标档位被拒的次数)—— 用于判定这条拒绝是**本次**
/// 命令产生的新事实,而不是历史转写。
fn effort_refusal_count(screen: &str, target: &str) -> usize {
    screen
        .lines()
        .filter(|line| is_effort_refusal(line, target))
        .count()
}

/// 只从本次新增的精确拒绝提取白名单枚举和安全别名，不回传终端原文。
pub(crate) fn effort_capability_evidence(
    baseline: &str,
    screen: &str,
    target: &str,
) -> Option<RuntimeCapabilityEvidence> {
    if effort_refusal_count(screen, target) <= effort_refusal_count(baseline, target) {
        return None;
    }
    let lines: Vec<&str> = screen.lines().collect();
    let start = lines
        .iter()
        .rposition(|line| is_effort_refusal(line, target))?;
    let mut logical = vec![lines[start].trim().to_string()];
    // vt100 给的是物理行。折行边界可能吞掉分隔空格，保留直拼与补空格两种
    // 候选；全部仍须通过精确解析，且有界、遇到新提示 / 新通知即停。
    for continuation in lines.iter().skip(start + 1).take(8) {
        if let Some(evidence) = logical
            .iter()
            .find_map(|candidate| parse_effort_capability_text(candidate, target))
        {
            return Some(evidence);
        }
        let trimmed = continuation.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('›')
            || trimmed.starts_with('•')
            || trimmed.starts_with('■')
            || trimmed == "/status"
        {
            return None;
        }
        let mut next = Vec::with_capacity(logical.len() * 2);
        for candidate in logical {
            let insert_space = !candidate.chars().last().is_some_and(char::is_whitespace)
                && !continuation.chars().next().is_some_and(char::is_whitespace);
            let variants = if insert_space { 2 } else { 1 };
            for variant in 0..variants {
                let extra = continuation.len() + variant;
                if candidate.len() + extra > 1024 {
                    continue;
                }
                let mut joined = candidate.clone();
                if variant == 1 {
                    joined.push(' ');
                }
                joined.push_str(continuation);
                if next.len() == 256 {
                    return None;
                }
                next.push(joined);
            }
        }
        logical = next;
    }
    logical
        .iter()
        .find_map(|candidate| parse_effort_capability_text(candidate, target))
}

fn parse_effort_capability_text(text: &str, target: &str) -> Option<RuntimeCapabilityEvidence> {
    let line = text.trim();
    let line = line.strip_prefix("■ ").unwrap_or(line);
    let prefix = format!("Reasoning level '{target}' {EFFORT_UNAVAILABLE_MARK} ");
    let payload = line.strip_prefix(&prefix)?;
    let (alias, available) = payload.split_once(". Available: ")?;
    if alias.trim() != alias
        || alias.len() > RUNTIME_MODEL_ALIAS_MAX_BYTES
        || !alias.starts_with("kaya/")
        || alias.len() == "kaya/".len()
        || !is_safe_picker_label(alias)
    {
        return None;
    }
    let mut values = Vec::new();
    for raw in available.strip_suffix('.')?.split(',') {
        let value = raw.trim().to_lowercase();
        if codex_effort_levels().contains(&value.as_str()) && !values.contains(&value) {
            values.push(value);
        }
    }
    if values.is_empty() {
        return None;
    }
    Some(RuntimeCapabilityEvidence {
        model_alias: alias.to_string(),
        available_values: values,
    })
}

/// 这一行是不是 codex 拒绝**目标档位**的原生文案。
///
/// 只认三段同时成立:`Reasoning level` + 逐字的 `'目标'` + `is
/// unavailable for` —— 缺一不可(避免把别的报错当档位不可用)。
fn is_effort_refusal(line: &str, target: &str) -> bool {
    let lower = line.to_lowercase();
    if !lower.contains("reasoning level") {
        return false;
    }
    if !line.contains(&format!("'{target}'")) {
        return false;
    }
    lower.contains(EFFORT_UNAVAILABLE_MARK)
}

/// 思考档位核验:优先**新鲜 `/status`** 的 reasoning 证据,不足时重开
/// `/model` picker 读当前档位标记。
///
/// 两条路都拿不到证据 → **不得 applied**(spec §8「未核验不 applied」)。
fn verify_thinking(drv: &mut Driver, target: &str) -> Result<(), FieldError> {
    if verify_thinking_by_status(drv, target).is_ok() {
        return Ok(());
    }
    verify_thinking_by_picker(drv, target)
}

/// 新鲜 `/status` 证据:读**最后一块** `/status` 输出里的 reasoning 档位。
///
/// - 必须有逐字的 `/status` 回显行(没有它就没有「这一块是命令产物」的
///   证据);
/// - 只看**它之后**的 `Model:` 行 —— 历史块不算;
/// - **新鲜性**:命令之后必须**新渲染**了一块(见
///   [`status_block_is_fresh`])—— 否则读到的是旧块;
/// - 档位必须与目标**逐字相等**(归一后)。
fn verify_thinking_by_status(drv: &mut Driver, target: &str) -> Result<(), FieldError> {
    let before = read_baseline(drv)?;
    drv.press(RuntimeKey::Text("/status".into()))?;
    let screen = drv.press(RuntimeKey::Enter)?;
    let evidence = await_fresh_status_evidence(drv, &before, &screen, status_block_is_fresh)?;
    let reasoning = evidence.reasoning.ok_or_else(FieldError::verify_failed)?;
    if status_matches(&reasoning, target) {
        Ok(())
    } else {
        Err(FieldError::verify_failed())
    }
}

/// 新鲜性:命令之后**新渲染**了一块 `/status`。
///
/// - **块数增加** → 新的块在屏上(每次 `/status` 都追加一块);
/// - **最后一块的内容变了** → 滚动淘汰旧块时块数不增,但内容变了
///   (档位变了 → `Model:` 行尾部的 `(reasoning …)` 变了)。
///
/// 两条都不成立 → 读到的是**旧块**(命令还没被 codex 渲染)→ 不算证据。
fn status_block_is_fresh(before: &str, after: &str) -> bool {
    if status_block_count(after) > status_block_count(before) {
        return true;
    }
    last_status_signature(after) != last_status_signature(before)
}

/// /status 输出**分帧异步渲染**的有界等待(0.167.1 真机实测,controller
/// run `08f237729e72`:Enter 后第一帧只是菜单关闭 + 回显,完整状态块**下一
/// 帧**才到 —— 单帧读取会在过渡帧上误判 verify_failed)。
///
/// 纪律(与 `permission_row_state` 等既有有界等待同款):
/// - 只**重读画面**,绝不重复命令;每次读都过 Driver 的身份 / 实例代号 /
///   预算 / 单步闸;
/// - 逐帧独立判定(解析 + 新鲜性),任何一帧证明不了就取下一帧,**不拼接**;
/// - 有界(固定次数 + 既有字段 / 请求预算双闸);画面稳定(渲染完成)或
///   预算耗尽即 fail closed,不无限等。
const STATUS_RENDER_ATTEMPTS: usize = 5;

/// composer / 命令菜单仍持有已提交命令 → Enter 被吞(菜单或别的组件消费了
/// 按键,正文没提交)→ 屏上那块**不是**本次命令的产物,必须拒绝。
///
/// 实测被吞形态(composer 里留着命令文本,与命令真正被消费后的「composer
/// 清空、只剩块回显行」相对):
/// - composer 行:`› /status`(真机);
/// - 菜单行:`› /status      show current session configuration`(菜单
///   开着时 Enter 被菜单吞掉)。
///
/// 块回显行是**裸** `/status`(无提示符前缀),不受影响;块标题
/// (`>_ OpenAI Codex …`)不含命令文本,也不受影响。
fn composer_holds_command(screen: &str, command: &str) -> bool {
    screen.lines().any(|line| {
        let trimmed = line.trim();
        trimmed.starts_with(['›', '>']) && trimmed.contains(command)
    })
}

/// **核验**路径(apply 之后)的有界等待:必须 `fresh`(块数增加或签名
/// 变化)—— 值已变,渲染过渡期旧块仍在屏上,绝不能把旧值当新值。
///
/// 0.167.1 饱和屏(controller run 28c399c78ccf / cdc5e670c335 实证:
/// `/status` 块 + composer 占满整屏,新块把旧块滚出,可见块数与值都不变)
/// 下「块数 / 值」判据同时失效的**同值**形态不在本场景(apply 改变目标值),
/// 仍按原判据 —— 拿不到新块证据就 not_proven,不把同值旧块当新值。
fn await_fresh_status_evidence(
    drv: &mut Driver,
    before: &str,
    first_frame: &str,
    fresh: fn(&str, &str) -> bool,
) -> Result<CodexStatusEvidence, FieldError> {
    let mut screen = first_frame.to_string();
    for attempt in 0..STATUS_RENDER_ATTEMPTS {
        // Enter 被吞(composer/菜单仍持命令)→ 这块不是本次命令的产物。
        if !composer_holds_command(&screen, "/status") {
            if let Some(evidence) = last_status_evidence(&screen) {
                if fresh(before, &screen) {
                    return Ok(evidence);
                }
            }
        }
        if attempt + 1 == STATUS_RENDER_ATTEMPTS {
            break;
        }
        match drv.observe() {
            Ok(next) => screen = next,
            // 画面稳定(渲染已结束)→ 最后一帧已经判过,fail closed。
            Err(_) => break,
        }
    }
    Err(FieldError::verify_failed())
}

/// **探测**路径(只读当前值)的有界等待。
///
/// 与核验不同,探测读的是**当前值**(只读命令、字段变更全部经串行驱动,
/// 探测期间零并发变更),证据口径(2026-11-12 按 controller run
/// `80e18607cd05` 真实 flush 时序重修):
///
/// 1. 两键都用 `press_key_only`(写后不读)—— 真机上 codex 对 Enter
///    的文本响应**快过 press 的内部读**(80e18607cd05 实证:Enter 后先
///    到 380B **纯样式重绘**(文本投影不变),~300ms 后到 441B 块绘制;
///    press 的 settle 窗口把块帧整段消费掉,自有观察永远见不到渲染
///    活动)。写后不读,渲染活动只能由本函数自己的身份闸观察见证;
///    codex 从按键到任意文本输出的实测最小延迟 ~240ms,远慢于第一次
///    轮询(~ms),「整块渲染早于首次观察」在物理上不可达。
/// 2. 接受条件(同时成立,逐帧独立判定):
///    - **亲眼见到命令后的渲染活动**(某次自有观察读到 Enter 之后的
///      画面变化)—— 排除命令零渲染(冻住 / 排队未画)的陈旧形态;
///    - **composer 不再持有命令**([`composer_holds_command`] 为 false)
///      —— Enter 被消费、不是被菜单吞掉;
///    - **块完整**(`complete`:本字段的段在场)—— 排除分帧渲染的
///      半截块;
///    - **画面彻底稳定**(候选帧之后再观察一单步无变化)—— 此刻的块
///      是渲染结束的最终产物;任何更晚的变更(包括并发人为交互触发的
///      重绘)都会先被观察读到、推翻稳定确认后重新判定。
/// 3. 值判定仍由调用方逐字比对(闭集 / 目标值);预算 / 身份失败保持
///    fail-closed,不重发命令,不拼接多帧。
fn await_probe_status_evidence(
    drv: &mut Driver,
    complete: fn(&CodexStatusEvidence) -> bool,
) -> Result<CodexStatusEvidence, FieldError> {
    // 本循环的每一帧都来自 Enter 写后自有观察读到的**画面变化** —— 第一帧
    // 读到本身就证明命令后有真实渲染活动(冻住 / 零渲染 → 首观察即无变化,
    // 直接 fail closed);候选帧还须再过一单步稳定确认。
    let mut pending_frame: Option<String> = None;
    for attempt in 0..STATUS_RENDER_ATTEMPTS {
        let screen = match pending_frame.take() {
            Some(frame) => frame,
            None => match drv.observe_change() {
                Ok(Some(frame)) => frame,
                // 命令后零渲染活动(画面不变 / 读失败)→ 陈旧形态。
                Ok(None) | Err(_) => break,
            },
        };
        if composer_holds_command(&screen, "/status") {
            continue;
        }
        let Some(evidence) = last_status_evidence(&screen) else {
            continue;
        };
        if !complete(&evidence) {
            continue;
        }
        // 完整候选 + 已见渲染活动 → 稳定性确认;还在渲染就换新帧重新判定。
        if attempt + 1 == STATUS_RENDER_ATTEMPTS {
            break;
        }
        match drv.observe_change() {
            Ok(None) => return Ok(evidence),
            Ok(Some(next)) => pending_frame = Some(next),
            Err(_) => break,
        }
    }
    Err(FieldError::verify_failed())
}

/// 屏上 `/status` 块的数量(每块以**逐字的** `/status` 回显行开头)。
///
/// composer 里那条 `› /status`(输入回显)与斜杠菜单行都不算回显行。
fn status_block_count(screen: &str) -> usize {
    screen
        .lines()
        .filter(|line| line.trim() == "/status")
        .count()
}

/// 最后一块 `/status` 的(模型锚点, reasoning 档位)签名。
fn last_status_signature(screen: &str) -> Option<(String, Option<String>)> {
    last_status_evidence(screen).map(|evidence| (evidence.model, evidence.reasoning))
}

/// picker 兜底:重开 `/model`,在**已识别区域**里读当前档位标记,再证明
/// picker 关了。
///
/// 实测 codex-cli 0.166.0 的 `/model` picker **只渲染模型行**(没有档位
/// 段)—— 所以这条兜底路径在 0.166.0 上拿不到证据(fail-closed)。它按
/// 设计保留:某个版本的 `/status` 不展示 reasoning 时才走它。
///
/// **只读不提交**:核验路径绝不往 picker 里按 Enter(那是「提交某一行」
/// 的动作,核验不该改状态)。
fn verify_thinking_by_picker(drv: &mut Driver, target: &str) -> Result<(), FieldError> {
    let baseline = read_baseline(drv)?;
    let baseline_lines: Vec<&str> = baseline.lines().map(|line| line.trim()).collect();
    let screen = drv.open_picker(
        &[RuntimeKey::Text("/model".into()), RuntimeKey::Enter],
        MODEL_PICKER_EVIDENCE,
        MODEL_PICKER_FOOTER,
        // 闭合证明**只**认原生标题与页脚(与模型路径同一口径):焦点标记
        // 是二进制静态推断的形态,拿它当独立证据会被正文里任意一个
        // `❯`/`▸` 开头的行骗到 —— 那样会把「picker 已关」误判成「还开着」,
        // 字段误报失败、后续字段被 cleanup_failed 无辜拦下。
        &[],
        false,
        None,
    )?;
    drv.observe_picker_anchors(&screen);
    let region = discover_last_picker_region(&screen, MODEL_PICKER_EVIDENCE, MODEL_PICKER_FOOTER)
        .ok_or_else(FieldError::verify_failed)?;
    let row = locate_effort_row(&screen, target, region).ok_or_else(FieldError::verify_failed)?;
    let line = screen.lines().nth(row).unwrap_or_default();
    let marked = has_current_marker(line, MODEL_CURRENT_MARKERS);
    // 关掉重开的 picker,并**证明**它真的关了(证明不了 → 字段失败,
    // 由收尾清理兜底,不许留一个没人管的 picker)。
    let screen = drv.press(RuntimeKey::Escape)?;
    if !drv.picker_closed_after_commit(&screen) {
        return Err(FieldError::verify_failed());
    }
    // 新鲜性:目标行逐字出现在基线里 → 这一行不是本次新产生的 → 不算证据。
    if baseline_lines.contains(&line.trim()) {
        return Err(FieldError::verify_failed());
    }
    if marked {
        Ok(())
    } else {
        Err(FieldError::verify_failed())
    }
}

/// picker 区域里的「当前档位行」。
///
/// - **不是模型行**:codex 的模型行带序号(`1. `/`2. `)—— 模型名里带
///   档位词时不能被当档位行。序号前有**焦点标记**(`› 2. …`),所以先剥
///   标记再判序号(见 [`strip_row_focus_marker`]);
/// - 命中多行 → 歧义 → 不认;命中 0 行 → 该 picker 不提供这个档位。
fn locate_effort_row(screen: &str, target: &str, region: PickerRegion) -> Option<usize> {
    let mut hits: Vec<usize> = Vec::new();
    for (index, line) in region.lines(screen) {
        let content = strip_row_focus_marker(line.trim_start());
        if is_indexed_row(content) {
            continue;
        }
        if token_contains(content, target) {
            hits.push(index);
        }
    }
    if hits.len() == 1 {
        Some(hits[0])
    } else {
        None
    }
}

/// 剥掉行首的焦点标记(只做**形状**识别,不作闭合证据)。
///
/// 真机实测 codex 的焦点标记是 `›`(U+203A)—— `› 1. <锚点>` 这种行不剥
/// 标记就认不出 `N.` 序号,模型行会被误当档位行(模型锚点里含档位词时
/// 就会把模型行读成当前档位 → 误报 applied)。
fn strip_row_focus_marker(line: &str) -> &str {
    for marker in ROW_FOCUS_MARKERS {
        if let Some(rest) = line.strip_prefix(marker) {
            return rest.trim_start();
        }
    }
    line
}

/// 行是不是 codex 的**模型行**(带 `N.` 序号 —— 模型列表带编号)。
fn is_indexed_row(line: &str) -> bool {
    let digits = line.chars().take_while(|c| c.is_ascii_digit()).count();
    digits > 0 && line.chars().nth(digits) == Some('.')
}

/// Permission:走 codex-cli 0.167.0 的 thread-scoped 闭集直参。
///
/// `auto` 映射到 `/permissions :workspace --reviewer=user`，`read only`
/// 映射到 `/permissions :read-only`。两条命令都是编译期常量，不接收任意
/// profile、policy 或 reviewer。启动前的 legacy picker 会过滤 Read Only，
/// legacy auto 还会经 `UpdateApprovalsReviewer` 写入全局 reviewer；直参后
/// 服务发现 picker 可提供 Read Only 的只读核验。
///
/// 闭集外零写入；直参不得打开模态层，提交后仍须取得新鲜 `/status` 或
/// 只读 picker 证据。
fn apply_permission(drv: &mut Driver, target: &str) -> Result<(), FieldError> {
    let command = match target.trim() {
        "auto" => "/permissions :workspace --reviewer=user",
        "read only" => "/permissions :read-only",
        _ => return Err(FieldError::unsupported()),
    };
    // isolated-test 验收标记:Permission 是 thread-scoped 闭集直参
    // (`/permissions :read-only` 等),生产路径**不用 picker 提交** ——
    // 但它同样是真实的原生交互序列,必须留下与 picker 路径同款的零正文
    // 标记(与模型 / 思考字段同一套证据口径)。标记落在**命令之前**:闭集
    // 闸已过、接下来确实要发键;标记只证明交互**尝试**,不证明 applied。
    crate::verify_trace::log_open_sequence();
    drv.press(RuntimeKey::Text(command.to_string()))?;
    let screen = drv.press(RuntimeKey::Enter)?;
    if discover_last_picker_region(&screen, PERMISSION_EVIDENCE, PERMISSION_FOOTER).is_some() {
        drv.set_picker_evidence(PERMISSION_EVIDENCE, PERMISSION_FOOTER, &[]);
        drv.observe_picker_anchors(&screen);
        drv.set_picker_open(true);
        return Err(FieldError::unsupported());
    }
    verify_permission(drv, target)
}

/// Permission 核验:优先**新鲜 `/status`** 的 `Permissions:` 行,不足时
/// 重开 `/permissions` 读**目标行**的 `(current)` 标记。
///
/// 两条路都必须是**无歧义**的:
/// - `/status` 的 `Permissions:` 值必须**逐字等于**目标 preset 的期望值
///   (`Workspace (Ask for approval)` / `Read Only (Ask for approval)`);
/// - picker 兜底读**目标行的当前标记**(`(current)`),不是整屏找文字。
///
/// 历史 transcript / 屏上残留的旧渲染**都不算证据**。
fn verify_permission(drv: &mut Driver, target: &str) -> Result<(), FieldError> {
    if verify_permission_by_status(drv, target).is_ok() {
        return Ok(());
    }
    verify_permission_by_picker(drv, target)
}

/// picker 里的目标行(行号)。
///
/// 实测 codex-cli 0.166.0 的行形态:
///
/// ```text
/// › 1. Ask for approval  Read and edit workspace files and run commands, with approval required for …
///   2. Approve for me    Only ask for actions detected as potentially unsafe
/// ```
///
/// - 行首是**焦点标记**(`›`),后面是**序号** `N.`,再后面才是**标签**;
/// - 标签与说明之间是**空白列**(实测 ≥2 个空格),说明可能折行到后续行;
/// - 行尾可能挂 `(current)` / `(disabled)` / `(disabled: <原因>)` 标记。
///
/// 标签取**紧跟序号之后**的那一段(到第一处 2 个以上空白为止),再摘掉
/// 末尾的行标记 —— 这样「标签」不会被说明文字里的同名词骗到。
///
/// **命中多行 → 歧义 → 不认**(上游把 preset `auto` 渲染成两行:
/// `Ask for approval` 与 `Approve for me`,后者是另一个 reviewer)。
fn locate_permission_row(screen: &str, label: &str, region: PickerRegion) -> Option<usize> {
    let mut hits: Vec<usize> = Vec::new();
    for (index, line) in region.lines(screen) {
        let Some(row_label) = permission_row_label(line) else {
            continue;
        };
        if row_label.eq_ignore_ascii_case(label) {
            hits.push(index);
        }
    }
    if hits.len() == 1 {
        Some(hits[0])
    } else {
        None
    }
}

/// 在 picker 区域里定位目标行 —— **等弹层渲染完**。
///
/// codex 的弹层是**逐行**渲染的:打开后的第一帧可能只有标题、行还没
/// 出来 —— 那时「目标行找不到」并不代表目标不存在(实测:真机上第二帧
/// 才有完整的四行)。所以这里有界地等新画面(每次最多一个单步时限),
/// 拿到完整渲染再定位。
///
/// 定位不到 → 字段级 `unsupported`(**零提交**):标题形态未知、目标不
/// 唯一、目标不存在,都不许猜。
fn permission_row_state(
    drv: &mut Driver,
    screen: &str,
    label: &str,
) -> Result<(String, usize, PickerRegion), FieldError> {
    let mut screen = screen.to_string();
    for _ in 0..PERMISSION_RENDER_ATTEMPTS {
        // 区域取**最后一次**标题渲染(与模型路径同一口径):屏上若留着旧
        // picker 渲染,共享的「取最早」口径会认到旧的。
        if let Some(region) =
            discover_last_picker_region(&screen, PERMISSION_EVIDENCE, PERMISSION_FOOTER)
        {
            if let Some(row) = locate_permission_row(&screen, label, region) {
                return Ok((screen, row, region));
            }
        }
        // 还没渲染完 → 等下一帧(超时只是「这一帧没变化」,不是结论)。
        match drv.observe() {
            Ok(next) => screen = next,
            Err(_) => {
                if drv.field_remaining().is_zero() {
                    return Err(FieldError::verify_failed());
                }
            }
        }
    }
    Err(FieldError::unsupported())
}

/// 一行的**标签**(不是说明文字)。
///
/// 返回 `None` = 这不是一条选项行(没有序号 / 标签为空)。
fn permission_row_label(line: &str) -> Option<String> {
    let content = strip_row_focus_marker(line.trim_start());
    if !is_indexed_row(content) {
        return None;
    }
    let after_index = &content[content.find('.')? + 1..];
    let head = after_index.trim_start();
    // 标签到第一处「2 个以上空白」为止(没有则取整行)。
    let head = match head.find("  ") {
        Some(pos) => &head[..pos],
        None => head,
    };
    let label = strip_row_marker(head.trim());
    if label.is_empty() {
        None
    } else {
        Some(label.to_string())
    }
}

/// 摘掉行尾的标记(`(current)` / `(disabled)` / `(disabled: …)`)。
///
/// **只认已知标记**:不认识的括号尾巴原样保留 —— 那说明这一行的形态我们
/// 不认识,标签就不该被认成目标。
fn strip_row_marker(label: &str) -> &str {
    for marker in ["(current)", "(disabled"] {
        if let Some(rest) = label.strip_suffix(marker) {
            return rest.trim_end();
        }
    }
    // `(disabled: <原因>)` —— 整段摘掉。
    if let Some(index) = label.find(" (disabled:") {
        return label[..index].trim_end();
    }
    label
}

/// 新鲜 `/status` 核验:读**最后一块** `/status` 输出里的 `Permissions:` 行。
///
/// - 必须有逐字的 `/status` 回显行(没有它就没有「这一块是命令产物」的
///   证据);
/// - 只看**它之后**的 `Permissions:` 行 —— 历史块不算;
/// - **新鲜性**:命令之后必须**新渲染**了一块(见
///   [`permission_status_is_fresh`])—— 否则读到的是旧块;
/// - 值必须与目标 preset 的期望值**逐字相等**。
fn verify_permission_by_status(drv: &mut Driver, target: &str) -> Result<(), FieldError> {
    let Some((_, expected)) = PERMISSION_STATUS_VALUES
        .iter()
        .find(|(value, _)| *value == target.trim())
    else {
        return Err(FieldError::unsupported());
    };
    let before = read_baseline(drv)?;
    drv.press(RuntimeKey::Text("/status".into()))?;
    let screen = drv.press(RuntimeKey::Enter)?;
    let evidence = await_fresh_status_evidence(drv, &before, &screen, permission_status_is_fresh)?;
    let observed = evidence.permissions.ok_or_else(FieldError::verify_failed)?;
    if observed != *expected {
        return Err(FieldError::verify_failed());
    }
    Ok(())
}

/// 新鲜性:命令之后**新渲染**了一块 `/status`(或权限值变了)。
///
/// - **块数增加** → 新的块在屏上(每次 `/status` 追加一块);
/// - **最后一块的权限值变了** → 滚动淘汰旧块时块数不增,但内容变了。
///
/// 两条都不成立 → 读到的是**旧块** → 不算证据。
fn permission_status_is_fresh(before: &str, after: &str) -> bool {
    if status_block_count(after) > status_block_count(before) {
        return true;
    }
    last_permission_value(after) != last_permission_value(before)
}

/// 最后一块 `/status` 的权限值。
fn last_permission_value(screen: &str) -> Option<String> {
    last_status_evidence(screen).and_then(|evidence| evidence.permissions)
}

/// picker 兜底:重开 `/permissions`,读**目标行**的当前标记,再证明 picker
/// 关了。
///
/// 行级证据(不是整屏找文字):目标行 = 标签匹配的那一行,且该行带
/// `(current)`。
///
/// **新鲜性**:目标行逐字出现在基线里 → 这一行不是本次新产生的(是上一次
/// 渲染的旧行)→ 不算生效证据。
///
/// **只读不提交**:核验路径绝不往 picker 里按 Enter。
fn verify_permission_by_picker(drv: &mut Driver, target: &str) -> Result<(), FieldError> {
    let Some((_, label)) = PERMISSION_LABELS
        .iter()
        .find(|(value, _)| *value == target.trim())
    else {
        return Err(FieldError::unsupported());
    };
    // 基线:打开核验 picker **之前**的屏幕(受单字段预算约束)。
    let baseline = read_baseline(drv)?;
    let baseline_lines: Vec<&str> = baseline.lines().map(|line| line.trim()).collect();
    let screen = drv.open_picker(
        &[RuntimeKey::Text("/permissions".into()), RuntimeKey::Enter],
        PERMISSION_EVIDENCE,
        PERMISSION_FOOTER,
        // 闭合证明**只**认原生标题与页脚(与模型 / 思考路径同一口径)。
        &[],
        false,
        None,
    )?;
    drv.observe_picker_anchors(&screen);
    let (screen, row, _region) =
        permission_row_state(drv, &screen, label).map_err(|_| FieldError::verify_failed())?;
    let line = screen.lines().nth(row).unwrap_or_default();
    let marked = has_current_marker(line, PERMISSION_CURRENT_MARKERS);
    // 关掉重开的 picker,并**证明**它真的关了(证明不了 → 字段失败,
    // 由收尾清理兜底,不许留一个没人管的 picker)。
    let screen = drv.press(RuntimeKey::Escape)?;
    if !drv.picker_closed_after_commit(&screen) {
        return Err(FieldError::verify_failed());
    }
    // 新鲜性:目标行逐字出现在基线里 → 这一行不是本次新产生的 → 不算证据。
    if baseline_lines.contains(&line.trim()) {
        return Err(FieldError::verify_failed());
    }
    if marked {
        Ok(())
    } else {
        Err(FieldError::verify_failed())
    }
}

/// 只读原生探测(Task 6I):发一次 `/status`,读当前会话的**真实**字段值。
///
/// 这是 thinking / Permission 的前向 baseline、返回场景当前值与 fresh C
/// 出厂默认的**唯一**证据来源(codex 的这两个字段不上状态栏,生产只读
/// 投影读不到会话当前值)。探测读的是**当前值**(零并发变更的只读命令),
/// 证据口径与核验**不同**(探测:消费 + 完整 + 稳定,见
/// [`await_probe_status_evidence`];核验:必须 `fresh`,见
/// [`await_fresh_status_evidence`]):
///
/// - 必须有逐字的 `/status` 回显行 + 本字段的段完整(reasoning 后缀 /
///   `Permissions:` 行)+ **Enter 确实被消费**([`composer_holds_command`]
///   为 false)+ **亲眼见到命令后的渲染活动** + **画面彻底稳定**;块是
///   **分帧异步渲染**的(0.167.1 真机:Enter 后先纯样式重绘、~300ms 后
///   块才上屏,也可能有过渡帧),探测两键都 `press_key_only`(写后不读),
///   渲染活动只能由探测自己的身份闸观察见证(只重读画面,不重复命令);
/// - thinking:读最后一块的 `(reasoning <档位>, …)` 后缀;档位落在数据层
///   闭集([`codex_effort_levels`])里 → 返回归一后的档位;闭集外 → 返回
///   固定 `"unknown"` token(**读到了真实值,但它不是可往返的闭集档位** ——
///   与「没读到」严格区分,不猜、不换档);
/// - permission:读最后一块的 `Permissions:` 精确值,逐字反查
///   [`PERMISSION_STATUS_VALUES`] 映射回闭集 preset;映射不到(如全新
///   会话的出厂 `Workspace (granular)`)→ 同样返回 `"unknown"`
///   (**绝不把 granular 伪记成 auto**);
/// - 拿不到证据(无回显行 / Enter 被吞 / 段不完整 / 预算耗尽)→
///   `verify_failed`(not_proven),不是 unsupported。
///
/// 探测只发 `/status` 正文 + Enter 各一键(只读命令,不改任何配置);
/// 真实发键之前留一次零正文 `runtime_native_probe` 标记(与字段 apply 的
/// `runtime_open_sequence` 区分:这是探测交互,不是写入交互)。调用方
/// (命令壳)负责身份 / 空闲 / 写域等门槛;本函数复用 Driver 的逐步闸
/// (身份 / 实例代号 / 预算)。
///
/// 标记语义是 **attempt(交互真的开始发了)**,不是 applied:它落在全部
/// **零按键前置闸**之后 —— 字段闭集(下面的 `match`)与首次
/// [`read_baseline`] 都通过、接下来确实要发第一个键时才留。初始读失败
/// 会零按键返回,因此**不留标记**(2026-11-14 #185:旧实现把标记放在读
/// 之前,一次读失败会留下一个零键的「探测发生过」痕迹,报告分不清
/// 「发了 /status 但没读到」与「根本没开始」)。
pub(crate) fn probe_session_field(
    session: &mut dyn RuntimeSession,
    field: RuntimeConfigField,
) -> Result<String, FieldError> {
    let field_name: &'static str = match field {
        RuntimeConfigField::Thinking => "thinking",
        RuntimeConfigField::Permission => "permission",
        // model 在状态栏上,不开探测(闭集外 → unsupported,零写入、零标记)。
        RuntimeConfigField::Model => return Err(FieldError::unsupported()),
    };
    let mut drv = Driver::new(session, "codex");
    drv.begin_field(1);
    let _baseline = read_baseline(&mut drv)?;
    // 第一个零键前置闸已过,下面确实要发键 → 这才是 attempt 的起点。
    crate::verify_trace::log_native_probe(field_name);
    // 写后不读:渲染活动必须留给下面的自有观察见证(见
    // `await_probe_status_evidence`)。
    drv.press_key_only(RuntimeKey::Text("/status".into()))?;
    drv.press_key_only(RuntimeKey::Enter)?;
    match field {
        RuntimeConfigField::Thinking => {
            let evidence =
                await_probe_status_evidence(&mut drv, |evidence| evidence.reasoning.is_some())?;
            let level = evidence.reasoning.ok_or_else(FieldError::verify_failed)?;
            let level = level.trim().to_lowercase();
            if !codex_effort_levels().contains(&level.as_str()) {
                // 读到了真实档位,但不在数据层闭集里 → 固定 unknown token
                // (可往返性由调用方按生产弹窗候选再判;这里不猜、不换档)。
                return Ok("unknown".to_string());
            }
            Ok(level)
        }
        RuntimeConfigField::Permission => {
            let evidence =
                await_probe_status_evidence(&mut drv, |evidence| evidence.permissions.is_some())?;
            let value = evidence.permissions.ok_or_else(FieldError::verify_failed)?;
            // 映射不到(如出厂 `Workspace (granular)`)→ 固定 unknown
            // token:读到了真实权限段,但它不是闭集 preset。
            Ok(PERMISSION_STATUS_VALUES
                .iter()
                .find(|(_, status)| *status == value)
                .map_or("unknown", |(preset, _)| *preset)
                .to_string())
        }
        RuntimeConfigField::Model => Err(FieldError::unsupported()),
    }
}
