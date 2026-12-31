// crates/kaya-core/src/llm/tool_registry.rs
//
// Tool trait + ToolRegistry.
//
// The Tool trait is the abstraction for all LLM-callable tools (run_shell, probe_env, etc.).
// ToolRegistry is the central registry that maps tool names to instances.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::llm::locale::Locale;
use crate::llm::types::ToolDefinition;

// ─── ToolError ────────────────────────────────────────────────────────────

/// Which stage of the run_shell 4-stage pipeline produced a `Denied`.
///
/// Mirrors the `stage` string field on the `ToolCallCompleted` event the
/// chat loop emits. The audit judge (`auditEval.ts::evaluateDeterministic`)
/// replays recorded `tool-call-decided` events against the live policy /
/// safety gates; **decision** + **stage** together disambiguate "policy
/// denied at stage 1" from "safety denied at stage 2" from "exec failed
/// at stage 3" — drift between Rust live and TS replay surfaces as
/// `stage-mismatch` if the strings ever disagree.
///
/// **Adding a stage**: extend this enum, the `match` in
/// `kaya_core::llm::agent::run_chat_loop` that maps the error to a
/// stage string, the `ToolCallCompleted.stage` event field, AND the
/// `src/lib/safety.ts` / `runShellPolicy.ts` TS mirrors (the latter
/// don't have the stage, but their decision text must match).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeniedStage {
    /// Stage 1: capability allowlist / blacklist denied the command.
    /// (e.g. `du | sort` whitelist, `cat` blacklist, `foobarunknowncmd`
    /// whitelist miss → "base 'foo' not in safe allowlist"). Source:
    /// `policy.rs::check_run_shell_policy`.
    Policy,
    /// Stage 2: DANGEROUS / REPL / OPERATION regex table denied. Source:
    /// `safety.rs::check_command_safety`.
    Safety,
    /// Catch-all for deny paths outside the run_shell gate pipeline (e.g. a
    /// future `list_dir` CWD-escape gate).
    Other,
}

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    /// Registry 级「工具不存在」:模型叫了本回合注册表里没有的工具
    /// (瘦身回合 / 幻觉工具名)。与 `TargetNotFound` 严格区分 ——
    /// 2026-09-29 前两者混用 NotFound,IM 侧把「tab 滚动日志缺失」
    /// 误报成「工具不存在」,喂回模型的 [HOST_TOOL_NOT_FOUND] 也把
    /// 工具自带的「改用 terminal_read」指引吞掉。
    #[error("tool not found: {0}")]
    NotFound(String),

    /// 工具存在且已执行,但目标资源不存在(tab 已关闭、滚动日志
    /// 缺失等)。stage 映射为 "target_not_found",喂回模型时保留工具
    /// 自撰的 message(含「改用 xx」/「valid tabs: …」指引)。
    #[error("target not found: {0}")]
    TargetNotFound(String),

    #[error("invalid args: {0}")]
    InvalidArgs(String),

    #[error("execution failed: {0}")]
    Execution(String),

    /// `Denied { stage, reason }` is a STRUCTURED error — the stage is part
    /// of the variant, not derived from a string prefix. The historical
    /// `Denied(String)` required the chat loop to do
    /// `if msg.starts_with("blocked by policy") ... else if ... else ...`,
    /// which was fragile: a single typo in `run_shell.rs`'s prefix string
    /// silently misclassified the audit event and the audit-judge
    /// deterministic-replay pass reported bogus drift.
    #[error("denied at stage {stage:?}: {reason}")]
    Denied { stage: DeniedStage, reason: String },

    // Constructed by `run_shell.rs::execute` when the subprocess hits
    // its 8-second timeout. The chat loop's match arm
    // (`ToolError::Timeout => "timeout"`) is the *only* consumer, and
    // the warning here is a cargo false positive — the variant IS
    // constructed, but only behind the `run_shell` impl's execute
    // method, which is reached through `Box<dyn Tool>::execute`. The
    // dead_code lint doesn't trace through trait objects.
    #[allow(dead_code)]
    #[error("timeout")]
    Timeout,

    /// Round-117: 用户点击 ⏹,在工具执行期间传播过来。
    /// chat loop 在 `agent.rs` 的 `t.execute` 周围用 `tokio::select!`
    /// 包了一层 `wait_for_abort` —— abort 胜出时返回 `Aborted`,
    /// 然后在 stage mapping 里 stamp 成
    /// `ToolCallCompleted.stage = "aborted"`,以便 audit judge
    /// 区分 abort 跟普通 exec 失败。
    #[allow(dead_code)]
    #[error("aborted by user")]
    Aborted,
}

// ─── ToolResult ──────────────────────────────────────────────────────────

#[derive(Debug)]
pub struct ToolResult {
    pub output: String,
    /// Tool-specific metadata (e.g., for run_shell: exit_code, timed_out, redactions).
    pub metadata: Option<Value>,
}

// ─── Tool trait ──────────────────────────────────────────────────────────

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    /// 同名 run_shell 是否由可写工作区执行。只能由宿主实现声明，不取模型参数。
    fn is_workspace_shell(&self) -> bool {
        false
    }
    /// 隔离 host_turn 下受限宿主工具的暴露/执行鉴权（如本机队列 report/reflect 与已授权配置编辑）。
    fn isolated_host_call_allowed(&self, _args: Option<&Value>) -> bool {
        false
    }
    /// Tool description shown to the LLM. `Cow<'_, str>` so simple tools
    /// can return `Cow::Borrowed("static string")` (zero allocation),
    /// while tools with dynamic descriptions (e.g. run_shell, which
    /// inlines the policy::ALLOWED_BASES whitelist prose) can return
    /// `Cow::Owned(format!(...))`.
    /// `locale` 是当回合语言(zh-CN | en),决定描述文案的语言。
    fn description(&self, locale: Locale) -> Cow<'_, str>;
    /// 参数 JSON Schema。`locale` 与 description 同口径 —— schema 里的
    /// param description 也是模型可见文案,随当回合语言本地化;
    /// 无文案分支的实现用 `_locale` 透传。
    fn parameters_schema(&self, locale: Locale) -> Value;
    /// Round-117: `abort_rx` 是 chat loop 给工具的取消信号。
    /// `watch::Receiver<bool>` 是 clone-cheap (refcount bump) 的,
    /// 跟 `LLMClient::stream_chat` 已经接收的 abort_rx 是同一种类型。
    /// `true` 意味着"用户按了 ⏹,尽快返回"。工具实现可以选择:
    /// (a) 不收 (用 `_abort_rx`),适用于同步/毫秒级操作 (list_dir / probe_env / tavily)
    /// (b) 在 `tokio::select!` 里跟主工作 race,abort 胜出时 kill 子进程并返回 `ToolError::Aborted`
    ///     (run_shell 用的就是这个模式)
    /// `locale` 是当回合语言,供工具输出文案做本地化(暂以 `_locale` 透传)。
    async fn execute(
        &self,
        args: Value,
        abort_rx: tokio::sync::watch::Receiver<bool>,
        locale: Locale,
    ) -> Result<ToolResult, ToolError>;
}

// ─── 内置 provider 工具裁剪(2026-10-22)─────────────────────────────────

/// 超出内置模型的工具上限时依次移除低优先级工具，核心功能不参与裁剪。
pub const BUILTIN_TOOL_DROP_PRIORITY: &[&str] = &[
    "tavily_extract",
    "agent_manage",
    "schedule_manage",
    "task_queue",
    "tavily_search",
];

/// 内置模型工具表里的**不可裁工具**集合(单一来源,2026-10-22 review
/// R4-8:此前这份名单在文档注释与单元测试里各抄一份,注释那份已过期
/// ——「agent_config 三件套」在两工具合并后只剩两件)。
///
/// 这些工具是**本回合语义必备**:核心驾驶(run_shell / terminal_read /
/// terminal_write / list_dir / probe_env)、状态汇报(agent_state /
/// agent_report)、任务清单(task_list)、配置面(agent_config /
/// agent_config_analyze)。
///
/// 消费方:单元测试的「核心工具不得进裁剪表」守护(本文件)与
/// `src-tauri/src/llm_commands.rs` 的基础态余量断言。
pub const BUILTIN_CORE_TOOLS: &[&str] = &[
    "run_shell",
    "terminal_read",
    "terminal_write",
    "list_dir",
    "probe_env",
    "agent_state",
    "agent_report",
    "task_list",
    "agent_config",
    "agent_config_analyze",
];

/// 未开启 Coding 且未配置 Tavily 时的基础工具集。
pub const DESKTOP_BASE_TOOLS: &[&str] = &[
    "probe_env",
    "run_shell",
    "list_dir",
    "terminal_read",
    "agent_state",
    "agent_report",
    "task_list",
    "schedule_manage",
    "task_queue",
    "agent_config",
    "agent_config_analyze",
    "agent_manage",
];

/// 桌面工具表里**按形态条件注册**的工具(不进基础态清单,但登记在案 ——
/// 漂移检测要能区分「基础工具少了」与「多了一个形态工具」)。
///
/// 「在 / 不在」都合法:它们本来就只在特定形态出现。
/// - `terminal_write`:coding 模式总闸开时注册;
/// - `tavily_search` / `tavily_extract`:配了 Tavily key 时注册。
///
/// 注:另有一类工具**登记在基础态清单里、但可能因环境缺失而不注册**
/// (`$HOME` 未设导致 `agent_home()` 解析失败)，见
/// [`DESKTOP_ENV_DEPENDENT_TOOLS`] —— 那不是「形态条件」,是环境性缺失。
pub const DESKTOP_OPTIONAL_TOOLS: &[&str] = &["terminal_write", "tavily_search", "tavily_extract"];

/// Coding 自动汇报的最小只读工具集。注册完成后按此表 retain，未来新增
/// 工具默认被移除，任务、日程、配置、Agent 变更与非必要网络工具均不在场。
///
/// 2026-11-04(#172):移除 `run_shell`。普通 `npm install <pkg>` 之类并不在
/// policy / safety 的全量禁止之列,而自动回合的输入含不可信终端内容 ——
/// 汇报回合因此带着一条 shell 执行面。只读汇报只保留「读」的工具:
/// `probe_env` / `list_dir` / `terminal_read` / `agent_state` / `agent_report`。
pub const DESKTOP_READ_ONLY_REPORT_TOOLS: &[&str] = &[
    "probe_env",
    "list_dir",
    "terminal_read",
    "agent_state",
    "agent_report",
];

/// 基础工具中依赖 `agents::config::agent_home()` 的条目。
pub const DESKTOP_ENV_DEPENDENT_TOOLS: &[&str] = &["agent_config", "agent_config_analyze"];

// ─── ToolRegistry ────────────────────────────────────────────────────────

#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: HashMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.name().to_string(), tool);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    /// 只保留白名单工具。用于高权限边界的最小 profile：新增工具若未显式
    /// 加入白名单会默认被摘除，而不是随常驻注册路径悄然获得执行能力。
    pub fn retain_only(&mut self, allowed: &[&str]) {
        self.tools
            .retain(|name, _| allowed.contains(&name.as_str()));
    }

    /// 当前注册工具数(内置 provider 上限裁剪的判定依据,2026-10-22)。
    pub fn len(&self) -> usize {
        self.tools.len()
    }

    /// 当前是否一个工具都没注册(瘦身回合的工具表恒空)。
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// 当前注册的工具名(排序后)。
    ///
    /// 2026-10-22:桌面壳层用它做「基础态工具集漂移检测」—— 注册表与
    /// [`DESKTOP_BASE_TOOLS`] 清单不一致时(新增工具忘了更新清单,或清单
    /// 里的工具没注册)记一条 app_log warn,避免「上限触顶 → 静默丢功能」
    /// 这类降级变成无声故障。
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.tools.keys().cloned().collect();
        names.sort();
        names
    }

    /// 2026-10-22:内置模型(yunhou `/chat` 代理)服务端 tools 上限触顶时
    /// 的确定性裁剪 —— 按 `drop_priority` 顺序(越靠前越低优先、越先被
    /// 摘)摘除已注册工具,直到 `len() <= cap`;表内但本回合未注册的
    /// 名字跳过,不在表里的工具永不摘除。返回被摘除的工具名(顺序 =
    /// 摘除顺序,供 _llm_trace 记录)。
    ///
    /// 调用方必须在 `definitions()` **之前**裁剪:system prompt 的工具行
    /// 从 defs 派生,裁剪后两侧同源,不会出现「模型调了没注册的工具」。
    /// 优先级表摘完仍超 cap 时不做进一步兜底(保留核心工具,让 provider
    /// 侧预检哨兵如实报错,比静默摘核心工具好)。
    pub fn trim_to_cap(&mut self, cap: usize, drop_priority: &[&str]) -> Vec<String> {
        let mut dropped = Vec::new();
        for name in drop_priority {
            if self.tools.len() <= cap {
                break;
            }
            if self.tools.remove(*name).is_some() {
                dropped.push((*name).to_string());
            }
        }
        dropped
    }

    /// Round-11 fix(2026-07):`names()` 曾是「列出可用工具」设置面板的
    /// `#[allow(dead_code)]` 占位;面板从未上线,`definitions()` 已经给出
    /// 同等信息外加描述与 schema(`run_chat_loop` 消费),当年连同锁它的
    /// 单测一起删掉。
    /// 2026-10-22:因桌面壳层的**基础态工具集漂移检测**(见
    /// [`DESKTOP_BASE_TOOLS`] 与 `src-tauri/src/llm_commands.rs` 的
    /// `llm_chat.base_tool_set_drift`)需要一份纯工具名清单,在同一 impl
    /// 内**重新引入** `names()` —— 消费方是壳层的漂移检测,不是设置面板。
    pub fn definitions(&self, locale: Locale) -> Vec<ToolDefinition> {
        let mut defs: Vec<ToolDefinition> = self
            .tools
            .values()
            .map(|t| ToolDefinition {
                name: t.name().to_string(),
                description: t.description(locale).into_owned(),
                parameters: t.parameters_schema(locale),
            })
            .collect();
        // 2026-08-24 prompt-cache 修复:必须按 name 排序输出。
        // `tools` 是 HashMap(RandomState 每实例随机种子),直接迭代
        // .values() 的顺序每次新建 registry 都不同 —— 而 llm_chat 每个
        // turn 都新建 ToolRegistry,导致请求体里 tools 数组顺序逐 turn
        // 变化,provider 侧前缀缓存(DeepSeek context caching /
        // OpenAI prompt caching)每轮必 miss。排序后同一工具集的字节
        // 序列跨 turn 稳定,前缀缓存才能命中。
        defs.sort_by(|a, b| a.name.cmp(&b.name));
        defs
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────

/// Round-117: 给单元测试用的 "dummy" abort receiver — 永远不 abort。
/// 工具直接单元测试不需要真 abort 行为,只想让 trait 编译过 + 跑得动。
#[cfg(test)]
pub fn dummy_abort_rx() -> tokio::sync::watch::Receiver<bool> {
    let (_tx, rx) = tokio::sync::watch::channel(false);
    rx
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct EchoTool;
    #[async_trait]
    impl Tool for EchoTool {
        fn name(&self) -> &str {
            "echo"
        }
        fn description(&self, _locale: Locale) -> Cow<'_, str> {
            Cow::Borrowed("echoes args")
        }
        fn parameters_schema(&self, _locale: Locale) -> Value {
            json!({"type": "object", "properties": {"msg": {"type": "string"}}})
        }
        async fn execute(
            &self,
            args: Value,
            _abort_rx: tokio::sync::watch::Receiver<bool>,
            _locale: Locale,
        ) -> Result<ToolResult, ToolError> {
            Ok(ToolResult {
                output: args.to_string(),
                metadata: None,
            })
        }
    }

    #[tokio::test]
    async fn register_and_lookup() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(EchoTool));
        let t = reg.get("echo").expect("echo registered");
        assert_eq!(t.name(), "echo");
        // Round-11 fix: assert via `definitions()` (the live
        // surface used by `run_chat_loop`) instead of the now-deleted
        // `names()` placeholder. `definitions()` exposes the same
        // tool-name info plus descriptions + schemas, so a future
        // Settings pane can re-derive `names` from it if needed.
        let defs = reg.definitions(Locale::ZhCn);
        let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["echo"]);
    }

    #[tokio::test]
    async fn missing_tool_returns_none() {
        let reg = ToolRegistry::new();
        assert!(reg.get("nope").is_none());
    }

    #[tokio::test]
    async fn definitions_includes_all_tools() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(EchoTool));
        let defs = reg.definitions(Locale::ZhCn);
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].name, "echo");
    }

    /// 可变名字的 dummy 工具,用于构造多工具 registry。
    struct NamedTool(&'static str);
    #[async_trait]
    impl Tool for NamedTool {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self, _locale: Locale) -> Cow<'_, str> {
            Cow::Borrowed("dummy")
        }
        fn parameters_schema(&self, _locale: Locale) -> Value {
            json!({"type": "object"})
        }
        async fn execute(
            &self,
            args: Value,
            _abort_rx: tokio::sync::watch::Receiver<bool>,
            _locale: Locale,
        ) -> Result<ToolResult, ToolError> {
            Ok(ToolResult {
                output: args.to_string(),
                metadata: None,
            })
        }
    }

    /// 2026-08-24 prompt-cache 回归:HashMap 迭代顺序随机,若
    /// `definitions()` 不排序,每个 turn 新建的 registry 输出的 tools
    /// 数组顺序都不同,provider 前缀缓存每轮必 miss。锁定:同一工具集
    /// 无论注册顺序如何,definitions() 的序列化字节必须完全一致。
    #[tokio::test]
    async fn definitions_order_is_deterministic_across_instances() {
        let mut reg_a = ToolRegistry::new();
        reg_a.register(Arc::new(NamedTool("run_shell")));
        reg_a.register(Arc::new(NamedTool("probe_env")));
        reg_a.register(Arc::new(NamedTool("list_dir")));
        reg_a.register(Arc::new(NamedTool("terminal_read")));

        // 同一套工具、不同注册顺序、不同 HashMap 实例(不同随机种子)。
        let mut reg_b = ToolRegistry::new();
        reg_b.register(Arc::new(NamedTool("terminal_read")));
        reg_b.register(Arc::new(NamedTool("list_dir")));
        reg_b.register(Arc::new(NamedTool("probe_env")));
        reg_b.register(Arc::new(NamedTool("run_shell")));

        let bytes_a = serde_json::to_string(&reg_a.definitions(Locale::ZhCn)).unwrap();
        let bytes_b = serde_json::to_string(&reg_b.definitions(Locale::ZhCn)).unwrap();
        assert_eq!(bytes_a, bytes_b, "tools 数组字节必须跨实例稳定");

        let names: Vec<String> = reg_a
            .definitions(Locale::ZhCn)
            .into_iter()
            .map(|d| d.name)
            .collect();
        assert_eq!(
            names,
            vec!["list_dir", "probe_env", "run_shell", "terminal_read"],
            "definitions() 必须按 name 排序输出"
        );
    }

    /// 2026-10-22 内置 provider 上限裁剪:按优先级表顺序摘,不在表里的
    /// 工具(核心)永不摘;表内未注册的名字跳过;cap 达标即停。
    #[test]
    fn trim_to_cap_drops_in_priority_order_only() {
        let mut reg = ToolRegistry::new();
        // 模拟桌面全开形态的子集:核心 + 低优先混合,共 6 个。
        for name in [
            "run_shell",
            "terminal_read",
            "tavily_search",
            "schedule_manage",
            "task_queue",
            "agent_config",
        ] {
            reg.register(Arc::new(NamedTool(name)));
        }
        assert_eq!(reg.len(), 6);

        // cap=4:按优先级表序摘 —— tavily_extract / agent_manage 未注册
        // (跳过),先摘 schedule_manage,再摘 task_queue(tavily_search
        // 排在表末,前两轮摘够就停);核心工具不动。
        let dropped = reg.trim_to_cap(4, BUILTIN_TOOL_DROP_PRIORITY);
        assert_eq!(dropped, vec!["schedule_manage", "task_queue"]);
        assert_eq!(reg.len(), 4);
        for kept in [
            "run_shell",
            "terminal_read",
            "tavily_search",
            "agent_config",
        ] {
            assert!(reg.get(kept).is_some(), "{kept} 必须保留");
        }

        // 已达标时零摘除。
        let dropped = reg.trim_to_cap(4, BUILTIN_TOOL_DROP_PRIORITY);
        assert!(dropped.is_empty());
        assert_eq!(reg.len(), 4);
    }

    /// 自动只读汇报的白名单不得含任何执行面或写入面。
    ///
    /// 2026-11-04(#172):`run_shell` 曾在白名单里。普通 `npm install <pkg>`
    /// 之类并不在 policy / safety 的全量禁止之列,而自动回合的输入含不可信
    /// 终端内容 —— 汇报回合因此带着一条 shell 执行面。只读汇报只允许「读」。
    #[test]
    fn read_only_report_profile_has_no_execution_or_write_surface() {
        for name in [
            "run_shell",
            "terminal_write",
            "task_list",
            "task_queue",
            "schedule_manage",
            "agent_config",
            "agent_config_analyze",
            "agent_manage",
            "tavily_search",
            "tavily_extract",
        ] {
            assert!(
                !DESKTOP_READ_ONLY_REPORT_TOOLS.contains(&name),
                "{name} 不得进入只读 profile"
            );
        }
        assert_eq!(
            DESKTOP_READ_ONLY_REPORT_TOOLS.to_vec(),
            vec![
                "probe_env",
                "list_dir",
                "terminal_read",
                "agent_state",
                "agent_report",
            ]
        );
    }

    #[test]
    fn read_only_report_profile_is_minimal_and_fail_closed_for_future_tools() {
        for name in DESKTOP_READ_ONLY_REPORT_TOOLS {
            assert!(
                DESKTOP_BASE_TOOLS.contains(name),
                "{name} 必须来自桌面基础工具"
            );
        }
        for name in [
            "task_list",
            "task_queue",
            "schedule_manage",
            "agent_config",
            "agent_config_analyze",
            "agent_manage",
            "terminal_write",
            "tavily_search",
            "tavily_extract",
        ] {
            assert!(
                !DESKTOP_READ_ONLY_REPORT_TOOLS.contains(&name),
                "{name} 不得进入只读 profile"
            );
        }
        let mut reg = ToolRegistry::new();
        for name in [
            "run_shell",
            "terminal_read",
            "task_queue",
            "agent_manage",
            "future_tool",
        ] {
            reg.register(Arc::new(NamedTool(name)));
        }
        reg.retain_only(DESKTOP_READ_ONLY_REPORT_TOOLS);
        assert_eq!(reg.names(), vec!["terminal_read"]);
        assert!(
            reg.get("run_shell").is_none(),
            "只读 profile 不得保留执行面"
        );
        assert!(reg.get("task_queue").is_none());
        assert!(reg.get("agent_manage").is_none());
        assert!(
            reg.get("future_tool").is_none(),
            "新增工具默认不得进入只读 profile"
        );
    }

    /// 优先级表摘完仍超 cap 时不动核心工具(留给 provider 预检如实报错)。
    #[test]
    fn trim_to_cap_never_drops_tools_off_priority_list() {
        let mut reg = ToolRegistry::new();
        for name in ["run_shell", "terminal_read", "list_dir"] {
            reg.register(Arc::new(NamedTool(name)));
        }
        let dropped = reg.trim_to_cap(1, BUILTIN_TOOL_DROP_PRIORITY);
        assert!(dropped.is_empty());
        assert_eq!(reg.len(), 3);
    }

    /// 优先级表内容守护(2026-10-22):核心驾驶 / 安全 / 意图工具不得入表。
    /// 新增工具时若想让它可裁,把名字加进表;若它是回合语义必备,别加。
    ///
    /// 不可裁集合取单一来源 [`BUILTIN_CORE_TOOLS`],不再在本文件另抄
    /// 一份(2026-10-22 review R4-8:注释那份已过期)。
    #[test]
    fn builtin_drop_priority_excludes_core_tools() {
        for core in BUILTIN_CORE_TOOLS {
            assert!(
                !BUILTIN_TOOL_DROP_PRIORITY.contains(core),
                "核心工具 {core} 不得进裁剪优先级表"
            );
        }
        // 表内无重复、无空名。
        let mut seen = std::collections::HashSet::new();
        for name in BUILTIN_TOOL_DROP_PRIORITY {
            assert!(
                !name.is_empty() && seen.insert(name),
                "优先级表异常: {name}"
            );
        }
    }

    // ─── 桌面基础态工具集(2026-10-22)───

    /// 桌面内置聊天的**基础态**工具集必须在内置代理上限下**留出余量**:
    /// 至少能再塞进 `tavily_search` 而不必摘掉基础态里的任何工具。
    ///
    /// 口径用清单长度与服务端上限推导,**不写死魔数**(配置优化两工具
    /// 合并前是 16 顶格,合并后 15 —— 数字会随工具增删变,余量不变式
    /// 才是要守的东西)。
    #[test]
    fn desktop_base_tool_set_leaves_headroom_under_server_cap() {
        let cap = crate::llm::yunhou_chat::MAX_BUILTIN_TOOLS;
        assert!(
            DESKTOP_BASE_TOOLS.len() < cap,
            "桌面基础态({} 个)必须至少留一个槽位给 tavily_search(上限 {cap})",
            DESKTOP_BASE_TOOLS.len()
        );
        let mut seen = std::collections::HashSet::new();
        for name in DESKTOP_BASE_TOOLS {
            assert!(
                !name.is_empty() && seen.insert(name),
                "基础态清单异常(空名 / 重复): {name}"
            );
        }
    }

    /// 环境性缺失工具(可能因 `$HOME` 未设而不注册)必须**都在基础态清单
    /// 里** —— 漂移检测的豁免名单按基础态清单过滤,名单里有基础态之外的
    /// 名字 = 豁免永远不生效。
    #[test]
    fn desktop_env_dependent_tools_are_subset_of_base_tools() {
        for name in DESKTOP_ENV_DEPENDENT_TOOLS {
            assert!(
                DESKTOP_BASE_TOOLS.contains(name),
                "环境性缺失工具 {name} 必须登记在基础态清单里"
            );
            assert!(
                !DESKTOP_OPTIONAL_TOOLS.contains(name),
                "环境性缺失工具 {name} 不是形态条件工具,不该登记在可选清单里"
            );
        }
    }

    /// 基础态里**不可裁**的工具(不在裁剪优先级表内的)必须 ≤ 服务端
    /// 上限 —— 否则裁剪表摘完仍超限 → 整轮报错(PR #122 的「工具数量
    /// 超限(>16)」全灭就是这么来的)。
    ///
    /// 注:基础态并非全部不可裁 —— `agent_manage`(装 / 更新编程 agent)
    /// 可按需移除。
    #[test]
    fn desktop_non_droppable_tools_fit_under_server_cap() {
        let cap = crate::llm::yunhou_chat::MAX_BUILTIN_TOOLS;
        let non_droppable = DESKTOP_BASE_TOOLS
            .iter()
            .filter(|name| !BUILTIN_TOOL_DROP_PRIORITY.contains(name))
            .count();
        assert!(
            non_droppable <= cap,
            "不可裁工具数 {non_droppable} 超过内置代理上限 {cap}"
        );
    }

    #[test]
    fn desktop_tool_profiles_keep_search_and_extract_under_cap() {
        let cap = crate::llm::yunhou_chat::MAX_BUILTIN_TOOLS;
        for coding in [false, true] {
            let mut reg = ToolRegistry::new();
            for name in DESKTOP_BASE_TOOLS.iter().chain(DESKTOP_OPTIONAL_TOOLS) {
                if coding || *name != "terminal_write" {
                    reg.register(Arc::new(NamedTool(name)));
                }
            }
            assert!(reg.trim_to_cap(cap, BUILTIN_TOOL_DROP_PRIORITY).is_empty());
            assert!(reg.get("tavily_search").is_some());
            assert!(reg.get("tavily_extract").is_some());
            assert!(reg.len() <= cap);
        }
    }
}
