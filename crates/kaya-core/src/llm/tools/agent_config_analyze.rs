// crates/kaya-core/src/llm/tools/agent_config_analyze.rs
//
// agent_config_analyze 工具 —— 通用 Agent 配置优化的**分析入口**
// (2026-10-22:原 `agent_config_inspect` + `agent_config_optimize_propose`
// 两个工具合并为一个,参数 `mode` 取 "inspect" / "propose")。
//
// 为什么要合并(工具槽位预算):桌面内置聊天走 yunhou `/chat` 代理,服务端
// tools 数量上限 16;而配置优化两个工具各占一个**常驻**槽位,基础态工具表
// 因此顶格 —— 用户配了 Tavily key 时只能把「联网搜索」整片摘掉(两个
// Tavily 工具都在裁剪优先级表最前)。合并后基础态 15 个,「普通用户 +
// Tavily」只掉 `tavily_extract`(网页正文提取),**保住 `tavily_search`**
// (真正的搜索)。
//
// 两个 mode 的语义(与合并前逐字一致):
// - `mode="inspect"` —— **只读**现状分析:结构化 JSON(哪个键现在是什么值
//   + 事实底座是什么 + 规则器能判定的确定性问题)。不写盘、不授权、不发事件。
// - `mode="propose"` —— 提交提案:Rust 校验器逐条审核后出建议卡事件,
//   **一行都不写盘**(写入的唯一入口是壳层命令 `agent_config_apply_proposal`,
//   信任根 = 用户在卡片上点「应用所选」)。
//
// 共用部分(agent 支持集 / 脱敏 `mask_value` / metadata_resolver / scrub
// level / sink)只保留一份实现 —— 见本文件与 `agent_config_optimize.rs`。
//
// 纪律(2026-10-21 spec §3 / §5.3):
// - 提案必须带出处(官方文档快照 / 模型库元数据 / kaya 内置条目),无出处
//   的条目被校验器直接拒 —— 防 LLM 幻觉(「防假档位」纪律)。
// - 校验器 fail-closed:未知 agent / 拒写键 / 白名单外 / 值域越界 /
//   用户显式值被非 fix 级改动 / 虚报分级 / 编造文档路径,逐项拦下。
// - 出卡的值走双层脱敏(键名敏感词表 + secret scrub),与
//   `agent_config action="read"` 同口径 —— 用户看到的不比模型少。

use crate::agents::config as agent_cfg;
use crate::agents::config_optimize::{
    config_keys, metadata_numeric_field, value_at, value_in_domain, writable_keys, MetadataBinding,
    ModelMetadata,
};
use crate::agents::tune::{tune_inspect, TuneStatus};
use crate::llm::config_optimize::ModelMetadataResolver;
use crate::llm::locale::Locale;
use crate::llm::scrub::{scrub_text, ScrubLevel};
use crate::llm::tool_registry::{Tool, ToolError, ToolResult};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// `mode` 的两个合法取值(参数 schema 的 enum 与运行期校验同源)。
pub const MODE_INSPECT: &str = "inspect";
pub const MODE_PROPOSE: &str = "propose";

#[derive(Deserialize)]
struct Args {
    agent_id: String,
    /// "inspect" | "propose"。缺省 / 非法值 → InvalidArgs(明确回两个合法值)。
    #[serde(default)]
    mode: Option<String>,
    /// 逐项反序列化(见 `proposal_items`):一项类型不对(比如 `grade: 5`)
    /// 不该让**整份提案**报废 —— 那正是「任一项不过即把该项移入
    /// rejected,其余项照常进卡」要修的问题。仅 mode="propose" 需要。
    #[serde(default)]
    items: Option<Vec<serde_json::Value>>,
}

/// 规则器判定的确定性问题。
///
/// **只有固定短码 + 键名,没有自然语言 detail**(2026-10-22):code 已是
/// 机器可判的固定码,原先并列的 `detail` 是一句**硬编码中文**说明 ——
/// 既不随 locale 走(en locale 的 agent 也会拿到中文散文),又和 code 语义
/// 重复。消费方是 LLM(inspect 的 JSON 输出)与 Rust 测试,前端不读这个
/// 结构(无 TS 镜像),故直接删字段而不是引入第二套 i18n 词汇表。
#[derive(Serialize, Clone, Debug)]
pub struct InspectIssue {
    /// 固定短码。
    pub code: String,
    /// 相关键(键名可上事件/上模型;值不上)。
    pub key: String,
}

/// inspect 输出(整体 JSON)。
#[derive(Serialize, Clone, Debug)]
pub struct InspectOutput {
    pub agent_id: String,
    pub config_path: String,
    pub exists: bool,
    /// 白名单内可检查的键的现值(脱敏后;缺失 = null)，含只读诊断键。
    pub current: BTreeMap<String, Value>,
    /// 可授权键清单。
    pub writable_keys: Vec<String>,
    /// 绑定模型的库元数据(事实底座)。
    pub model_metadata: Option<ModelMetadata>,
    /// 确定性初判问题。
    pub issues: Vec<InspectIssue>,
    /// tune inspect 结果(内置建议数据源)。
    pub tune_status: Option<TuneStatus>,
}

pub struct AgentConfigAnalyzeTool {
    /// claude-code / opencode 的 home(通常 $HOME)。
    pub home: PathBuf,
    /// kimi-code 的配置目录本体($KIMI_CODE_HOME 或 $HOME/.kimi-code,
    /// 与 `agent_config` 工具的 kimi_home 同语义)。
    pub kimi_home: PathBuf,
    /// codex 的配置目录($CODEX_HOME 或 $HOME/.codex)。
    pub codex_home: PathBuf,
    /// 绑定模型的库元数据解析器(壳层注入 —— 模型库在 src-tauri 侧,
    /// kaya-core 读不到;零网络、零外发,只读本机库文件)。
    pub metadata: ModelMetadataResolver,
    /// 建议卡事件的出口(mode="propose" 用)。
    pub sink: Arc<dyn crate::llm::agent_events::LlmEventSink>,
    pub conversation_id: String,
    /// 2026-10-24(review 轮 3 阻塞项 1):本工具所属回合的**来源**
    /// (`"desktop"` / `"im"` / `"peer"`)—— 由建工具表的一方钉死,随
    /// 提案事件上 wire。前端据此直接判定提案归属:桌面会话与 IM 渠道
    /// 共享 conversation id,「回合窗口 + 事件 ts」的推断不可靠
    /// (见 `events.rs::AgentConfigOptimizeProposed` 字段注释)。
    pub turn_origin: &'static str,
    /// 2026-10-24(review 轮 4 阻塞项):**产出提案的那一次回合的身份**
    /// (前端 listener 侧铸造的 `turnId`,经 `ChatArgs.turn_id` 上行)——
    /// 原样挂在提案事件上回传,前端据此把提案**精确**归位到产出它的回合。
    ///
    /// 为什么必须回传身份:inline 回合被中止(⏹)后同会话又起了普通回合,
    /// 被中止回合的工具调用仍可能跑完并发射提案(本工具忽略 abort_rx,
    /// agent loop 直接 await 工具完成),而它的发射时刻晚于新回合的开始
    /// 时刻 ⇒ 只按时间序推断会落到新回合头上 → inline 产物漏进 Chat 屏。
    /// 来源标记区分不了同源的两个桌面回合,身份可以。
    ///
    /// None = 未知来源回合(IM / peer 渠道 / CLI / 老 client)—— 提案事件
    /// 不带身份,前端退回时间序推断(旧行为)。
    pub turn_id: Option<String>,
    /// 设置页 inline 尝试身份;随提案事件原样回传。
    pub inline_optimize_attempt_id: Option<String>,
    /// **预留**:两个 mode 的脱敏档位恒为 Strict(「用户看到的 = 模型看到的」
    /// 是隐私口径,卡片若按用户档位放宽,用户看到的会比模型多)。本字段当前
    /// 不参与取值,保留是为了壳层装配形态与合并前一致。
    pub scrub_level: Arc<tokio::sync::Mutex<ScrubLevel>>,
}

impl AgentConfigAnalyzeTool {
    fn home_for(&self, agent_id: &str) -> &Path {
        match agent_id {
            "kimi-code" => &self.kimi_home,
            "codex" => &self.codex_home,
            _ => &self.home,
        }
    }
}

#[async_trait]
impl Tool for AgentConfigAnalyzeTool {
    fn name(&self) -> &str {
        "agent_config_analyze"
    }

    fn description(&self, locale: Locale) -> Cow<'_, str> {
        Cow::Borrowed(if locale.is_zh() {
            "分析某个编程 agent 的 CLI 配置。\
             mode=\"inspect\":只读现状分析,返回结构化 JSON(不写盘、不授权、零外发)。\
             返回内容:agent_id / config_path / exists / current(白名单内的脱敏现值，含只读诊断键) / \
             writable_keys(可提交写入提案的键) / model_metadata(绑定模型的库元数据，如上下文窗口) / \
             issues(确定性初判的问题) / tune_status(内置优化项现状)。\
             压缩阈值与上下文预留仅供诊断，不建议写入或手改；窗口上限、文档示例和经验比例不能证明推荐值。\
             没有可靠建议时直接说明保留现有配置，不必提交提案，也不要改用其它工具写配置。\
             mode=\"propose\":提交一份配置优化建议,由 Rust 校验器逐条审核后出建议卡。\
             **本工具不写任何配置** —— 它只产生卡片;真正落盘要用户在卡片上逐条勾选并点\
             「应用所选」,由壳层命令执行。\
             提案必须包含每条建议的出处:\
             grade=\"doc\" 时 source.kind=\"doc\" 且 source.ref 必须是该 agent 官方文档快照里\
             真实存在的文件路径(如 docs/agents/kimi-code/INDEX.md),\
             grade=\"fix\" 时 source.kind=\"metadata\" 且 source.ref 必须是绑定模型的库元数据字段\
             (如 context_window),\
             grade=\"kaya\" 时 source.kind=\"kaya_default\" 且 source.ref 必须是内置优化项的键。\
             没有出处的建议会被直接拒。\
             只能对 mode=\"inspect\" 返回的 writable_keys 里的键提建议;\
             其它键不能通过提案写入；只读诊断键也不要改为手动修改建议。\
             用户显式设置过的值不要用 doc / kaya 级去改动 —— 只有 fix 级(附事实底座出处)\
             才可以,否则会被拒。\
             提建议时 reason 用一句话说明为什么,current 填 inspect 返回的现值。\
             thinking_effort_mismatch 表示现值不在绑定模型的有效档位集合内:不得猜替代档、\
             绕过提案校验或建议直写 Codex 的 model_reasoning_effort;目录或投影错误应引导用户\
             在「设置 → 模型」修正声明并执行严格同步。\
             有可靠改进才用 mode=\"propose\" 提交提案。"
        } else {
            "Analyze the CLI config of a coding agent. \
             mode=\"inspect\": read-only analysis of the current state, returning structured JSON \
             (no writes, no authorization, no outbound traffic). \
             The result contains: agent_id / config_path / exists / current (allowlisted, masked \
             values, including read-only diagnostic keys) / writable_keys (keys that can be \
             proposed for writing) / model_metadata (e.g. context window) / issues (detected \
             problems) / tune_status (state of built-in recommendations). \
             Compaction thresholds and context reserves are for diagnosis only. Do not suggest \
             writing or manually replacing them: a context ceiling, doc example, or rule-of-thumb \
             percentage does not establish a recommended value. If nothing is supported by the \
             evidence, explain that the settings are being kept. Do not submit a proposal or use \
             a different tool to write the config. \
             mode=\"propose\": submit a set of config optimization suggestions. Every item is \
             reviewed by the Rust validator before it reaches the suggestion card. \
             **This tool never writes config** — it only produces a card; the actual write \
             happens only after the user ticks the items they want and presses \"Apply selected\", \
             and the shell command performs it. \
             Every suggestion must carry its source: for grade=\"doc\", source.kind=\"doc\" and \
             source.ref must be a file that really exists in that agent's official doc snapshot \
             (e.g. docs/agents/kimi-code/INDEX.md); for grade=\"fix\", \
             source.kind=\"metadata\" and source.ref must be a field of the bound model's library \
             metadata (e.g. context_window); for grade=\"kaya\", source.kind=\"kaya_default\" and \
             source.ref must be the key of a built-in optimization item. Suggestions without a \
             source are rejected. \
             Only propose changes for keys listed in writable_keys by mode=\"inspect\"; any \
             other key cannot be written through a proposal. Do not turn read-only \
             diagnostic keys into manual change recommendations. \
             Do not use doc/kaya grade to change a value the user has explicitly set — only the \
             fix grade (with a factual source) may do that, otherwise it is rejected. \
             Give a one-sentence reason per item and fill current with the value returned by \
             inspect. thinking_effort_mismatch means the current value is outside the bound \
             model's declared efforts: never guess a replacement, bypass proposal validation, \
             or suggest writing Codex model_reasoning_effort directly. For declaration or \
             projection errors, direct the user to Settings → Models to correct the declaration \
             and run strict sync. \
             Submit a proposal with mode=\"propose\" only for changes supported by evidence."
        })
    }

    fn parameters_schema(&self, locale: Locale) -> Value {
        if locale.is_zh() {
            json!({
                "type": "object",
                "properties": {
                    "agent_id": {
                        "type": "string",
                        "enum": ["claude-code", "kimi-code", "opencode", "codex"],
                        "description": "要分析哪个 agent 的配置"
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["inspect", "propose"],
                        "description": "inspect=只读现状分析;propose=提交优化建议(只出卡,不写盘)"
                    },
                    "items": {
                        "type": "array",
                        "maxItems": 32,
                        "description": "建议列表(仅 mode=\"propose\" 时必填,最多 32 条)",
                        "items": {
                            "type": "object",
                            "properties": {
                                "key_path": { "type": "string", "description": "点分键路径,必须来自 inspect 的 writable_keys" },
                                "current": { "description": "inspect 返回的现值(缺失填 null)" },
                                "proposed": { "description": "建议的新值" },
                                "grade": { "type": "string", "enum": ["fix", "doc", "kaya"], "description": "fix=事实修正(唯一可改用户显式值的级别) / doc=官方推荐 / kaya=kaya 意见" },
                                "reason": { "type": "string", "description": "一句话理由" },
                                "source": {
                                    "type": "object",
                                    "properties": {
                                        "kind": { "type": "string", "enum": ["doc", "metadata", "kaya_default"], "description": "出处种类(必须与 grade 一致)" },
                                        "ref": { "type": "string", "description": "doc=官方文档快照里的真实文件路径;metadata=模型元数据字段名;kaya_default=内置优化项的键" }
                                    },
                                    "required": ["kind", "ref"]
                                }
                            },
                            "required": ["key_path", "proposed", "grade", "source"]
                        }
                    }
                },
                "required": ["agent_id", "mode"]
            })
        } else {
            json!({
                "type": "object",
                "properties": {
                    "agent_id": {
                        "type": "string",
                        "enum": ["claude-code", "kimi-code", "opencode", "codex"],
                        "description": "Which agent's config to analyze"
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["inspect", "propose"],
                        "description": "inspect=read-only analysis of the current state; propose=submit optimization suggestions (card only, never writes)"
                    },
                    "items": {
                        "type": "array",
                        "maxItems": 32,
                        "description": "The suggestions (at most 32); required when mode=\"propose\"",
                        "items": {
                            "type": "object",
                            "properties": {
                                "key_path": { "type": "string", "description": "Dotted key path; must come from inspect's writable_keys" },
                                "current": { "description": "The current value returned by inspect (null when absent)" },
                                "proposed": { "description": "The proposed new value" },
                                "grade": { "type": "string", "enum": ["fix", "doc", "kaya"], "description": "fix=factual correction (the only grade that may change a user-set value) / doc=official recommendation / kaya=kaya's own opinion" },
                                "reason": { "type": "string", "description": "One-sentence reason" },
                                "source": {
                                    "type": "object",
                                    "properties": {
                                        "kind": { "type": "string", "enum": ["doc", "metadata", "kaya_default"], "description": "Source kind (must match the grade)" },
                                        "ref": { "type": "string", "description": "doc=real file path in the official doc snapshot; metadata=model metadata field name; kaya_default=key of a built-in optimization item" }
                                    },
                                    "required": ["kind", "ref"]
                                }
                            },
                            "required": ["key_path", "proposed", "grade", "source"]
                        }
                    }
                },
                "required": ["agent_id", "mode"]
            })
        }
    }

    async fn execute(
        &self,
        args: Value,
        _abort_rx: tokio::sync::watch::Receiver<bool>,
        locale: Locale,
    ) -> Result<ToolResult, ToolError> {
        let args: Args =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
        let zh = locale.is_zh();
        let mode = match args.mode.as_deref() {
            Some(MODE_INSPECT) => MODE_INSPECT,
            Some(MODE_PROPOSE) => MODE_PROPOSE,
            Some(other) => {
                // 只回合法值,不回显模型塞进来的任意串(免得把噪声带进上下文)。
                let shown: String = other.chars().take(32).collect();
                return Err(ToolError::InvalidArgs(if zh {
                    format!(
                        "agent_config_analyze: mode 只支持 \"{MODE_INSPECT}\" / \"{MODE_PROPOSE}\"(收到 \"{shown}\")"
                    )
                } else {
                    format!(
                        "agent_config_analyze: mode must be \"{MODE_INSPECT}\" or \"{MODE_PROPOSE}\" (got \"{shown}\")"
                    )
                }));
            }
            None => {
                return Err(ToolError::InvalidArgs(if zh {
                    format!("agent_config_analyze: 缺少 mode(取值 \"{MODE_INSPECT}\" / \"{MODE_PROPOSE}\")")
                } else {
                    format!(
                        "agent_config_analyze: missing mode (must be \"{MODE_INSPECT}\" or \"{MODE_PROPOSE}\")"
                    )
                }));
            }
        };
        let home = self.home_for(&args.agent_id);
        if agent_cfg::config_path_for(&args.agent_id, home).is_none() {
            return Err(ToolError::InvalidArgs(if zh {
                format!(
                    "agent_config_analyze: 不支持的 agent '{}' — 支持: {:?}",
                    args.agent_id,
                    agent_cfg::SUPPORTED_CONFIG_AGENTS
                )
            } else {
                format!(
                    "agent_config_analyze: unsupported agent '{}' — supported: {:?}",
                    args.agent_id,
                    agent_cfg::SUPPORTED_CONFIG_AGENTS
                )
            }));
        }

        match mode {
            MODE_INSPECT => self.inspect(&args.agent_id, home).await,
            _ => {
                let items = args.items.unwrap_or_default();
                if items.is_empty() {
                    return Err(ToolError::InvalidArgs(if zh {
                        "agent_config_analyze: mode=\"propose\" 必须带 items(建议列表,至少一条)"
                            .to_string()
                    } else {
                        "agent_config_analyze: mode=\"propose\" requires items (at least one suggestion)"
                            .to_string()
                    }));
                }
                crate::llm::tools::agent_config_optimize::propose(
                    crate::llm::tools::agent_config_optimize::ProposeInput {
                        agent_id: args.agent_id,
                        items,
                        home,
                        metadata: &self.metadata,
                        sink: self.sink.clone(),
                        conversation_id: &self.conversation_id,
                        turn_origin: self.turn_origin,
                        turn_id: self.turn_id.clone(),
                        inline_optimize_attempt_id: self.inline_optimize_attempt_id.clone(),
                    },
                    locale,
                )
                .await
            }
        }
    }
}

impl AgentConfigAnalyzeTool {
    /// mode="inspect":只读现状分析(结构化 JSON)。
    async fn inspect(&self, agent_id: &str, home: &Path) -> Result<ToolResult, ToolError> {
        let (path, exists, current) =
            agent_cfg::read_config_value(agent_id, home).map_err(|e| {
                // 读取错误压成「类别 + 路径」—— toml 的解析错误会回显出错
                // 的那一行(配置里可能有 api_key 明文),不进 LLM 上下文。
                ToolError::Execution(format!(
                    "agent_config_analyze: {}",
                    agent_cfg::sanitize_config_read_error(&e)
                ))
            })?;

        let metadata = (self.metadata)(agent_id.to_string()).await;
        let tune_status = tune_status_of(agent_id, home);
        let output = build_output(agent_id, &path, exists, &current, metadata, tune_status)?;
        let text = serde_json::to_string_pretty(&output)
            .map_err(|e| ToolError::Execution(format!("agent_config_analyze: {e}")))?;
        Ok(ToolResult {
            output: text,
            metadata: Some(json!({ "agent_id": agent_id, "mode": MODE_INSPECT, "exists": exists })),
        })
    }
}

/// 组装 inspect 输出(值走双层脱敏)。
fn build_output(
    agent_id: &str,
    path: &Path,
    exists: bool,
    current: &Value,
    metadata: Option<ModelMetadata>,
    tune_status: Option<TuneStatus>,
) -> Result<InspectOutput, ToolError> {
    let mut current_map: BTreeMap<String, Value> = BTreeMap::new();
    let mut issues: Vec<InspectIssue> = Vec::new();

    for spec in config_keys(agent_id) {
        let raw = value_at(current, spec.key_path);
        current_map.insert(
            spec.key_path.to_string(),
            match &raw {
                Some(v) => mask_value(spec.key_path, v, ScrubLevel::Strict, spec.sensitive),
                None => Value::Null,
            },
        );
        // 确定性初判:盘上的值落在声明值域之外 —— 这是可判的事实错误。
        if let Some(v) = &raw {
            if !value_in_domain(spec.kind, v) {
                issues.push(InspectIssue {
                    code: "value_out_of_domain".to_string(),
                    key: spec.key_path.to_string(),
                });
            }
            if spec.thinking_effort_domain {
                if let (Some(current_effort), Some(md)) = (v.as_str(), metadata.as_ref()) {
                    if !md.thinking_efforts.is_empty()
                        && !md
                            .thinking_efforts
                            .iter()
                            .any(|effort| effort == current_effort)
                    {
                        issues.push(InspectIssue {
                            code: "thinking_effort_mismatch".to_string(),
                            key: spec.key_path.to_string(),
                        });
                    }
                }
            }
        }
    }

    // tune 现状 → 内置建议数据源(tune 条目缺失 / 冲突是确定性问题)。
    if let Some(tune) = &tune_status {
        for item in &tune.items {
            match item.status {
                crate::agents::tune::TuneItemStatus::Missing => issues.push(InspectIssue {
                    code: "tune_item_missing".to_string(),
                    key: item.key.clone(),
                }),
                crate::agents::tune::TuneItemStatus::Conflict => issues.push(InspectIssue {
                    code: "tune_item_conflict".to_string(),
                    key: item.key.clone(),
                }),
                _ => {}
            }
        }
    }

    // 绑定模型的窗口只能判断现值是否超过上界，不能推出推荐值。
    if let Some(md) = &metadata {
        for spec in config_keys(agent_id) {
            let MetadataBinding::AtMost(field) = spec.metadata_binding else {
                continue;
            };
            if let Some((value, limit)) = value_at(current, spec.key_path)
                .and_then(|v| v.as_f64())
                .zip(metadata_numeric_field(md, field))
            {
                if value > limit as f64 {
                    issues.push(InspectIssue {
                        code: "context_conflict".to_string(),
                        key: spec.key_path.to_string(),
                    });
                }
            }
        }
    }

    Ok(InspectOutput {
        agent_id: agent_id.to_string(),
        config_path: path.display().to_string(),
        exists,
        current: current_map,
        writable_keys: writable_keys(agent_id)
            .map(|s| s.key_path.to_string())
            .collect(),
        model_metadata: metadata,
        issues,
        tune_status,
    })
}

/// 单值双层脱敏(键名敏感词表 + secret scrub)—— 与 `agent_config read` 同口径。
///
/// `sensitive=false` 时**只过 secret scrub**,不过键名敏感词表:可授权
/// 键的值域受限(整数 / 布尔 / 枚举),按叶子名做子串匹配会把
/// `model_auto_compact_token_limit` 这类「token 计数」误当成密钥遮掉。
pub fn mask_value(key_path: &str, value: &Value, level: ScrubLevel, sensitive: bool) -> Value {
    let leaf = key_path.rsplit('.').next().unwrap_or(key_path);
    let masked = if sensitive {
        let mut wrapper = serde_json::Map::new();
        wrapper.insert(leaf.to_string(), value.clone());
        let mut root = Value::Object(wrapper);
        agent_cfg::mask_json_secrets(&mut root);
        root.get(leaf).cloned().unwrap_or(Value::Null)
    } else {
        value.clone()
    };
    let text = serde_json::to_string(&masked).unwrap_or_default();
    let scrubbed = scrub_text(&text, level).text;
    match serde_json::from_str::<Value>(&scrubbed) {
        Ok(v) => v,
        // 脱敏后不再是合法 JSON —— 字符串一律退化成掩码,非字符串(数字/布尔)
        // 不可能是密钥,保留。
        Err(_) => match masked {
            Value::String(_) => Value::String("***".to_string()),
            other => other,
        },
    }
}

/// tune inspect(只读;失败即 None —— 不让内置项的读取失败拖垮整个 inspect)。
pub(crate) fn tune_status_of(agent_id: &str, home: &Path) -> Option<TuneStatus> {
    let kaya_home = crate::data_root::kaya_root()?;
    tune_inspect(agent_id, home, &kaya_home).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_value_masks_sensitive_leaf_keys() {
        let masked = mask_value(
            "env.ANTHROPIC_API_KEY",
            &json!("sk-ant-very-long-secret"),
            ScrubLevel::Strict,
            true,
        );
        assert!(masked.as_str().unwrap().contains("***"));
        assert!(!masked.as_str().unwrap().contains("very-long"));
    }

    #[test]
    fn mask_value_keeps_ordinary_values() {
        let masked = mask_value(
            "loop_control.reserved_context_size",
            &json!(50000),
            ScrubLevel::Strict,
            false,
        );
        assert_eq!(masked, json!(50000));
        let masked = mask_value("thinking.effort", &json!("high"), ScrubLevel::Strict, false);
        assert_eq!(masked, json!("high"));
    }

    #[test]
    fn token_count_keys_are_not_masked_as_secrets() {
        // 「token 计数」不是密钥 —— 通用子串启发式会误伤,白名单键按
        // 显式 sensitive 标记走。
        let masked = mask_value(
            "model_auto_compact_token_limit",
            &json!(110000),
            ScrubLevel::Strict,
            false,
        );
        assert_eq!(masked, json!(110000));
    }

    #[test]
    fn build_output_reports_out_of_domain_values() {
        let current = json!({ "thinking": { "effort": "ultra" } });
        let out = build_output(
            "kimi-code",
            std::path::Path::new("/tmp/config.toml"),
            true,
            &current,
            None,
            None,
        )
        .unwrap();
        assert!(out
            .issues
            .iter()
            .any(|i| i.code == "value_out_of_domain" && i.key == "thinking.effort"));
        assert_eq!(out.current.get("thinking.effort"), Some(&json!("ultra")));
        assert_eq!(out.current.get("thinking.enabled"), Some(&Value::Null));
    }

    #[test]
    fn build_output_reports_thinking_effort_mismatch_only_for_known_sets() {
        let current = json!({ "thinking": { "effort": "max" } });
        let metadata = |efforts: &[&str]| ModelMetadata {
            provider_id: "p".into(),
            model_id: "m".into(),
            thinking_efforts: efforts.iter().map(|value| value.to_string()).collect(),
            ..Default::default()
        };
        let mismatch = build_output(
            "kimi-code",
            std::path::Path::new("/tmp/config.toml"),
            true,
            &current,
            Some(metadata(&["low", "high"])),
            None,
        )
        .unwrap();
        assert!(mismatch.issues.iter().any(
            |issue| issue.code == "thinking_effort_mismatch" && issue.key == "thinking.effort"
        ));

        let matching = build_output(
            "kimi-code",
            std::path::Path::new("/tmp/config.toml"),
            true,
            &json!({ "thinking": { "effort": "high" } }),
            Some(metadata(&["low", "high"])),
            None,
        )
        .unwrap();
        assert!(!matching
            .issues
            .iter()
            .any(|issue| issue.code == "thinking_effort_mismatch"));

        let unknown = build_output(
            "kimi-code",
            std::path::Path::new("/tmp/config.toml"),
            true,
            &current,
            Some(metadata(&[])),
            None,
        )
        .unwrap();
        assert!(!unknown
            .issues
            .iter()
            .any(|issue| issue.code == "thinking_effort_mismatch"));
    }

    #[test]
    fn inspect_keeps_compaction_threshold_diagnostics_out_of_writable_keys() {
        for (agent, key, current) in [
            (
                "codex",
                "model_auto_compact_token_limit",
                json!({"model_auto_compact_token_limit": 900_000}),
            ),
            (
                "kimi-code",
                "loop_control.reserved_context_size",
                json!({"loop_control": {"reserved_context_size": 900_000}}),
            ),
            (
                "claude-code",
                "autoCompactWindow",
                json!({"autoCompactWindow": 900_000}),
            ),
            (
                "opencode",
                "compaction.reserved",
                json!({"compaction": {"reserved": 900_000}}),
            ),
        ] {
            let out = build_output(
                agent,
                Path::new("fixture-config"),
                true,
                &current,
                Some(ModelMetadata {
                    context_window: Some(200_000),
                    ..Default::default()
                }),
                None,
            )
            .unwrap();
            assert_eq!(out.current.get(key), Some(&json!(900_000)), "{agent}");
            assert!(
                out.issues
                    .iter()
                    .any(|i| i.code == "context_conflict" && i.key == key),
                "{agent}"
            );
            assert!(
                !out.writable_keys.iter().any(|writable| writable == key),
                "{agent}"
            );
        }
    }

    #[test]
    fn inspect_only_exposes_allowlisted_values() {
        let current = json!({
            "api_key": "sk-secret",
            "loop_control": { "reserved_context_size": 50000 }
        });
        let out = build_output(
            "kimi-code",
            Path::new("fixture-config"),
            true,
            &current,
            None,
            None,
        )
        .unwrap();
        assert!(!out.current.contains_key("api_key"));
        assert_eq!(
            out.current.get("loop_control.reserved_context_size"),
            Some(&json!(50000))
        );
        assert!(out
            .writable_keys
            .iter()
            .any(|k| k == "loop_control.compaction_max_attempts"));
        assert!(!out.writable_keys.iter().any(|k| k.contains("api_key")));
    }

    /// 工具名契约(2026-10-22 合并):桌面侧只有一个配置优化工具,
    /// 两个 mode 由 `mode` 参数区分 —— 旧名不得复活。
    #[test]
    fn tool_name_is_agent_config_analyze() {
        let tool = AgentConfigAnalyzeTool {
            home: PathBuf::from("/tmp"),
            kimi_home: PathBuf::from("/tmp"),
            codex_home: PathBuf::from("/tmp"),
            metadata: std::sync::Arc::new(|_agent_id: String| Box::pin(async { None })),
            sink: Arc::new(crate::llm::agent_events::NullSink),
            conversation_id: "c_test".to_string(),
            turn_origin: "desktop",
            turn_id: None,
            inline_optimize_attempt_id: None,
            scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Strict)),
        };
        assert_eq!(tool.name(), "agent_config_analyze");
        // schema 的 mode enum 恰为两个合法值。
        let schema = tool.parameters_schema(Locale::ZhCn);
        assert_eq!(
            schema["properties"]["mode"]["enum"],
            json!(["inspect", "propose"])
        );
        // description 必须覆盖两个 mode(模型要看得懂怎么用)。
        let zh = tool.description(Locale::ZhCn);
        assert!(zh.contains("inspect") && zh.contains("propose"));
    }

    /// 非法 mode 必须被拒(而不是默默按 inspect 跑)。
    #[tokio::test]
    async fn invalid_mode_is_rejected() {
        let tool = AgentConfigAnalyzeTool {
            home: PathBuf::from("/tmp"),
            kimi_home: PathBuf::from("/tmp"),
            codex_home: PathBuf::from("/tmp"),
            metadata: std::sync::Arc::new(|_agent_id: String| Box::pin(async { None })),
            sink: Arc::new(crate::llm::agent_events::NullSink),
            conversation_id: "c_test".to_string(),
            turn_origin: "desktop",
            turn_id: None,
            inline_optimize_attempt_id: None,
            scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Strict)),
        };
        let err = tool
            .execute(
                json!({ "agent_id": "kimi-code", "mode": "write" }),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect_err("非法 mode 必须被拒");
        let msg = err.to_string();
        assert!(msg.contains("inspect") && msg.contains("propose"), "{msg}");
    }

    /// 测试用工具构造(两个 mode 共用)。
    ///
    /// `conversation_id` 传空串 —— 提案流程的审计落盘按 conversation_id
    /// 分文件,空串直接跳过(`append_proposed_audit` 的既有约定),于是
    /// **本组测试不写盘**(提案路径本身也不写配置)。
    fn analyze_tool(
        sink: Arc<dyn crate::llm::agent_events::LlmEventSink>,
        home: PathBuf,
    ) -> AgentConfigAnalyzeTool {
        AgentConfigAnalyzeTool {
            home: home.clone(),
            kimi_home: home.clone(),
            codex_home: home,
            metadata: std::sync::Arc::new(|_agent_id: String| Box::pin(async { None })),
            sink,
            conversation_id: String::new(),
            turn_origin: "desktop",
            turn_id: None,
            inline_optimize_attempt_id: None,
            scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Strict)),
        }
    }

    /// 收集事件里的提案(只取 `AgentConfigOptimizeProposed`)。
    fn proposed_events(
        sink: &crate::llm::agent_events::RecordingSink,
    ) -> Vec<crate::llm::events::LlmEvent> {
        sink.snapshot()
            .into_iter()
            .filter(|e| {
                matches!(
                    e,
                    crate::llm::events::LlmEvent::AgentConfigOptimizeProposed { .. }
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn propose_keeps_valid_items_selectable_but_rejects_compaction_thresholds() {
        let dir = tempfile::tempdir().unwrap();
        let sink = Arc::new(crate::llm::agent_events::RecordingSink::new());
        let tool = analyze_tool(sink.clone(), dir.path().to_path_buf());
        let result = tool
            .execute(
                json!({
                    "agent_id": "kimi-code",
                    "mode": "propose",
                    "items": [
                        {
                            "key_path": "loop_control.reserved_context_size",
                            "proposed": 50_000,
                            "grade": "doc",
                            "source": {"kind": "doc", "ref": "docs/agents/kimi-code/INDEX.md"}
                        },
                        {
                            "key_path": "loop_control.compaction_max_attempts",
                            "proposed": 5,
                            "grade": "doc",
                            "source": {"kind": "doc", "ref": "docs/agents/kimi-code/INDEX.md"}
                        }
                    ]
                }),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert!(!dir.path().join("config.toml").exists());
        let events = proposed_events(&sink);
        let [crate::llm::events::LlmEvent::AgentConfigOptimizeProposed { items, .. }] =
            events.as_slice()
        else {
            panic!("expected one proposal event: {events:?}");
        };
        assert_eq!(items[0].group, "rejected");
        assert_eq!(
            items[0].reject_reason.as_deref(),
            Some("read_only_threshold")
        );
        assert_eq!(items[1].key_path, "loop_control.compaction_max_attempts");
        assert_eq!(items[1].group, "actionable");
        let metadata = result.metadata.unwrap();
        assert_eq!(metadata["actionable"], 1);
        assert_eq!(metadata["rejected"], 1);
    }

    /// 2026-10-22 review R4-5:`mode="propose"` 必须**真的走提案流程** ——
    /// 发建议卡事件、返回 metadata 带 `mode` 与 `proposal_id`。
    ///
    /// 此前只测了否定分支(非法 mode 被拒):若 `_` 臂与 `MODE_INSPECT` 臂
    /// 写反、或 items 空判被删,全部测试依然绿 —— 后果是「建议卡永远
    /// 不出」或「LLM 拿到空提案却说已提交」。
    #[tokio::test]
    async fn propose_mode_emits_proposal_event_with_metadata() {
        let sink = Arc::new(crate::llm::agent_events::RecordingSink::new());
        let tool = analyze_tool(sink.clone(), PathBuf::from("/tmp"));

        let out = tool
            .execute(
                json!({
                    "agent_id": "claude-code",
                    "mode": "propose",
                    "items": [{
                        "key_path": "autoCompactEnabled",
                        "current": null,
                        "proposed": true,
                        "grade": "kaya",
                        "reason": "开自动压缩",
                        "source": { "kind": "kaya_default", "ref": "autocompact" }
                    }]
                }),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect("mode=propose 必须走提案流程");
        let metadata = out.metadata.expect("提案必须带 metadata");
        assert_eq!(metadata["mode"], json!("propose"));
        let proposal_id = metadata["proposal_id"]
            .as_str()
            .expect("metadata 必须带 proposal_id")
            .to_string();
        assert!(!proposal_id.is_empty());

        // 建议卡事件必须发出(前端靠它渲染卡片)。
        let events = proposed_events(&sink);
        assert_eq!(events.len(), 1, "必须恰好发一条提案事件");
        match &events[0] {
            crate::llm::events::LlmEvent::AgentConfigOptimizeProposed {
                proposal_id: event_proposal_id,
                agent_id,
                items,
                turn_origin,
                ..
            } => {
                assert_eq!(event_proposal_id, &proposal_id);
                assert_eq!(agent_id, "claude-code");
                assert_eq!(items.len(), 1, "建议条目必须进卡");
                // 2026-10-24(review 轮 3 阻塞项 1):回合来源必须随提案
                // 事件上 wire —— 前端据此判定提案归属(桌面会话与 IM 渠道
                // 共享 conversation id,靠时间序推断不可靠)。
                assert_eq!(
                    *turn_origin,
                    Some("desktop"),
                    "提案事件必须带产出它的回合来源"
                );
            }
            other => panic!("事件类型不对:{other:?}"),
        }
    }

    /// 2026-10-24(review 轮 4 阻塞项):产出提案的**回合身份**必须随提案
    /// 事件回传 —— 前端据此把提案精确归位到产出它的那一次回合(同一桌面
    /// 会话里两个回合的来源标记都是 `desktop`,来源区分不了它们:被中止
    /// 的 inline 回合的工具调用仍可能跑完并发射提案,只按时间序会算到
    /// 后起的回合头上)。
    #[tokio::test]
    async fn propose_event_carries_turn_identity() {
        let sink = Arc::new(crate::llm::agent_events::RecordingSink::new());
        let mut tool = analyze_tool(sink.clone(), PathBuf::from("/tmp"));
        tool.turn_id = Some("turn-42".to_string());
        tool.inline_optimize_attempt_id = Some("attempt-42".to_string());
        tool.execute(
            json!({
                "agent_id": "claude-code",
                "mode": "propose",
                "items": [{
                    "key_path": "env.ANTHROPIC_BASE_URL",
                    "current": "https://example.invalid",
                    "proposed": "https://example.invalid/v1",
                    "grade": "fix",
                    "reason": "基址补 /v1",
                    "source_kind": "metadata",
                    "source_ref": "context_window",
                    "group": "actionable"
                }]
            }),
            crate::llm::tool_registry::dummy_abort_rx(),
            Locale::ZhCn,
        )
        .await
        .expect("mode=propose 必须走提案流程");
        let events = proposed_events(&sink);
        assert_eq!(events.len(), 1, "必须恰好发一条提案事件");
        match &events[0] {
            crate::llm::events::LlmEvent::AgentConfigOptimizeProposed {
                turn_id,
                inline_optimize_attempt_id,
                ..
            } => {
                assert_eq!(
                    turn_id.as_deref(),
                    Some("turn-42"),
                    "提案事件必须回传产出它的回合身份"
                );
                assert_eq!(
                    inline_optimize_attempt_id.as_deref(),
                    Some("attempt-42"),
                    "提案事件必须回传 inline 尝试身份,页面重载后仍能归位"
                );
            }
            other => panic!("事件类型不对:{other:?}"),
        }
    }

    /// `mode="propose"` + 空 items → InvalidArgs(不能让模型拿着空提案
    /// 换来一句「已提交」)。
    #[tokio::test]
    async fn propose_mode_with_empty_items_is_rejected() {
        let sink = Arc::new(crate::llm::agent_events::RecordingSink::new());
        let tool = analyze_tool(sink.clone(), PathBuf::from("/tmp"));
        let err = tool
            .execute(
                json!({ "agent_id": "claude-code", "mode": "propose", "items": [] }),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect_err("空 items 必须被拒");
        assert!(
            err.to_string().contains("items"),
            "错误信息应指明缺 items:{err}"
        );
        assert!(
            proposed_events(&sink).is_empty(),
            "被拒的提案不得发建议卡事件"
        );
    }

    /// `mode="inspect"` → 只读现状分析,**不发**提案事件(否则每次
    /// 「看看配置」都会弹一张建议卡)。
    #[tokio::test]
    async fn inspect_mode_does_not_emit_proposal_event() {
        let sink = Arc::new(crate::llm::agent_events::RecordingSink::new());
        let tool = analyze_tool(sink.clone(), PathBuf::from("/tmp"));
        let out = tool
            .execute(
                json!({ "agent_id": "claude-code", "mode": "inspect" }),
                crate::llm::tool_registry::dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect("mode=inspect 必须成功");
        let metadata = out.metadata.expect("inspect 必须带 metadata");
        assert_eq!(metadata["mode"], json!("inspect"));
        assert!(
            proposed_events(&sink).is_empty(),
            "inspect 不得发建议卡事件"
        );
    }
}
