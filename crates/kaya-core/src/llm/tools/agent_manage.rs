// crates/kaya-core/src/llm/tools/agent_manage.rs
//
// agent_manage 工具(2026-08-21)—— 聊天框内查询 / 安装 / 更新编程 agent,
// 是 Agents 面板按钮的聊天等价物(spec: docs/superpowers/specs/
// 2026-08-21-chat-agent-manage-design.md)。
//
// 安全边界(为什么不需要新的授权卡):
// - 工具参数只有 action 枚举 + agent_id(catalog 白名单校验),**没有
//   自由命令参数**;实际执行的命令完全由内置 catalog 决定,与用户在
//   面板点「安装」等价。因此不经 run_shell 的 policy/safety 五道关卡
//   (那五道关卡防的是 LLM 生成的 shell,这里没有),动作本身落 app_log
//   (src-tauri start_agent_action 已记)。
// - install/update 只是把任务交给注入的 starter(桌面端 = 复用
//   agents_install/agents_update 的后台引擎:单任务闸 + 事件流),
//   本工具立即返回,不阻塞回合;完成通知走前端 toast。
// - 细粒度配置(base_url/model/api_key)不归本工具 —— 引导去 agent_config
//   (有授权闸)或设置面板。
//
// starter 抽象让 kaya-core 保持 Tauri-free:桌面端注册时注入捕获
// AppHandle 的实现;测试注入 mock。headless CLI 不注册本工具(CLI 没有
// 安装引擎,prompt 条件行随之消失,模型不会幻觉调用)。

use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::agents::catalog::{load_catalog, load_catalog_from, InstallKind};
use crate::agents::detect::{
    detect_agent, detect_agent_with, managed_codex_bin_dir, managed_codex_owns,
};
use crate::agents::methods::ToolchainProbe;
use crate::llm::locale::Locale;
use crate::llm::scrub::{scrub_text, ScrubLevel};
use crate::llm::tool_registry::{Tool, ToolError, ToolResult};

pub use crate::agents::AgentActionKind;

/// 安装/更新任务的启动器(桌面端 = src-tauri 后台安装引擎;测试 = mock)。
/// async:桌面实现内部要 await spawn_blocking(方式选择做磁盘探测)。
#[async_trait]
pub trait AgentActionStarter: Send + Sync {
    async fn start(&self, agent_id: &str, kind: AgentActionKind) -> Result<(), String>;
}

pub struct AgentManageTool {
    /// catalog 覆盖目录(None = 生产路径 `agents.d`;测试注入
    /// tempdir,避免依赖进程 HOME)。status 与白名单校验共用。
    pub catalog_dir: Option<PathBuf>,
    /// 应用束搜索目录注入缝(None = 生产路径,走 `detect_agent` 的真实
    /// /Applications + ~/Applications;测试注入 `Some(vec![])` 保持确定性,
    /// 不读真实盘面)。review 2026-08-21:此前生产路径误传空切片,把应用束
    /// 探测整个关掉了 —— 「brew cask 只装 .app、CLI 不在 PATH」的 agent
    /// 在聊天 status 里永远误报未安装(面板却显示已装)。
    pub bundle_dirs: Option<Vec<PathBuf>>,
    /// 工具链快照注入缝(None = 生产路径逐 agent `ToolchainProbe::probe`;
    /// 测试注入确定性快照,不依赖开发机真实盘面)。2026-08-22 review:
    /// status 的可用方式判定与后台引擎同一套(`usable_methods`,update 含
    /// npm/brew 归属校验)—— 此前只看命令在不在 PATH,会向模型报告引擎
    /// 必然拒绝的「可用更新途径」。
    pub toolchain_probe: Option<ToolchainProbe>,
    /// status 输出的 secret scrubber 兜底级别(与 run_shell / agent_config
    /// 同源注入;review 2026-08-21:PRIVACY.md 声明「照常过 output scrub」,
    /// 此前实现没调 scrub,文档与代码不符)。
    pub scrub_level: Arc<tokio::sync::Mutex<ScrubLevel>>,
    /// install/update 任务启动器。
    pub starter: Arc<dyn AgentActionStarter>,
}

#[derive(Deserialize)]
struct Args {
    agent_id: String,
    action: String,
}

/// 方式的短名(status 渲染用)。
fn kind_name(kind: InstallKind) -> &'static str {
    match kind {
        InstallKind::Npm => "npm",
        InstallKind::Brew => "brew",
        InstallKind::Script => "script",
    }
}

impl AgentManageTool {
    /// status 的紧凑文本:已装版本 + 更新途径 / 未装 + 可用安装方式与推荐项。
    /// 纯同步阻塞函数(detect 会跑 `--version` 子进程、首次还可能等登录
    /// shell PATH 快照),由 execute 搬进 spawn_blocking 调用(N1 原则)。
    /// 文案按 locale 中英双语。
    fn status_text(
        catalog_dir: Option<&PathBuf>,
        bundle_dirs: Option<&[PathBuf]>,
        toolchain_probe: Option<&ToolchainProbe>,
        agent_id: &str,
        locale: Locale,
    ) -> Result<String, ToolError> {
        let zh = locale.is_zh();
        let catalog = match catalog_dir {
            Some(dir) => load_catalog_from(Some(dir)),
            None => load_catalog(),
        };
        let entry = catalog
            .agents
            .iter()
            .find(|a| a.id == agent_id)
            .ok_or_else(|| unknown_agent_err(agent_id, locale))?;
        // bundle_dirs 注入缝:None = 生产路径(真实应用束目录,只有 .app
        // 的 agent 才探测得到);Some = 测试确定性路径。
        let detected = match bundle_dirs {
            Some(dirs) => detect_agent_with(entry, dirs),
            None => detect_agent(entry),
        };
        // 可用性判定与后台引擎同一套(update 含 npm/brew 归属校验;
        // 2026-08-22 收敛到 methods.rs 单一来源)。
        let probe = match toolchain_probe {
            Some(p) => p.clone(),
            // 2026-09-13 改名覆盖层:probe 走 effective_commands(builtin ∪
            // overrides),改名用户的归属判定用实际命中的 bin。
            None => ToolchainProbe::probe_entry(entry),
        };
        let head = if detected.installed {
            match (&detected.version, zh) {
                (Some(v), true) => format!("{}({}):已安装,版本 {v}", entry.display_name, entry.id),
                (Some(v), false) => {
                    format!(
                        "{} ({}): installed, version {v}",
                        entry.display_name, entry.id
                    )
                }
                (None, true) => format!("{}({}):已安装,版本未知", entry.display_name, entry.id),
                (None, false) => format!(
                    "{} ({}): installed, version unknown",
                    entry.display_name, entry.id
                ),
            }
        } else if zh {
            format!("{}({}):未安装", entry.display_name, entry.id)
        } else {
            format!("{} ({}): not installed", entry.display_name, entry.id)
        };
        // 2026-08-21 review:已装时不再渲染 install 命令形态 —— 对已装的
        // agent 列「推荐:npm install -g …」会诱导模型建议用户重装;只给
        // 更新途径短名,更新动作走 action="update"(同样仅用户明确要求)。
        let tail = if detected.installed && entry.id == "codex" && probe.agent_bin.is_none() {
            if zh {
                "检测到的 Codex 副本不在当前启动入口，不能代为更新或卸载。".to_owned()
            } else {
                "The detected Codex copy is outside the current launch path, so Kaya cannot update or uninstall it.".to_owned()
            }
        } else if detected.installed && entry.id == "codex" && probe.codex_update_conflict() {
            if zh {
                "无法确认当前 Codex 安装的归属，请在 Agent 管理中检查安装来源。".to_owned()
            } else {
                "Kaya cannot verify the current Codex installation. Check its source in Agent Management.".to_owned()
            }
        } else if detected.installed {
            let updates = probe.usable_methods(entry, AgentActionKind::Update);
            let managed = entry.id == "codex" && managed_codex_owns(probe.agent_bin.as_deref());
            if updates.is_empty() && !managed {
                if zh {
                    "无可用更新途径(npm / brew 未装或不归管该安装,或缺 curl)。".to_string()
                } else {
                    "No usable update channel (npm / brew not installed or does not own this \
                     install, or curl is missing)."
                        .to_string()
                }
            } else {
                let kinds = if managed {
                    vec![if zh {
                        "Kaya 托管的官方发行包"
                    } else {
                        "official release managed by Kaya"
                    }]
                } else {
                    updates.iter().map(|m| kind_name(m.kind)).collect()
                };
                if zh {
                    format!(
                        "如需更新,可用途径:{}(仅用户明确要求时用 action=\"update\")。",
                        kinds.join(" / ")
                    )
                } else {
                    format!(
                        "To update, usable channels: {} (use action=\"update\" only when the \
                         user explicitly asks).",
                        kinds.join(" / ")
                    )
                }
            }
        } else {
            let installs = probe.usable_methods(entry, AgentActionKind::Install);
            if installs.is_empty() {
                if entry.id == "codex" && managed_codex_bin_dir().is_some() {
                    if zh {
                        "Kaya 可以在后台下载并校验官方 Codex 发行包。".to_owned()
                    } else {
                        "Kaya can download and verify the official Codex release in the background."
                            .to_owned()
                    }
                } else if zh {
                    "无可用安装方式(需要 npm / brew / curl 之一)。".to_string()
                } else {
                    "No usable install method (requires one of npm / brew / curl).".to_string()
                }
            } else {
                let list = installs
                    .iter()
                    .map(|m| {
                        format!(
                            "`{}`",
                            m.command_for(AgentActionKind::Install).unwrap_or_default()
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(if zh { " 或 " } else { " or " });
                let recommended = installs[0]
                    .command_for(AgentActionKind::Install)
                    .unwrap_or_default();
                if zh {
                    format!("可用安装方式:{list};推荐:{recommended}。")
                } else {
                    format!("Usable install methods: {list}; recommended: {recommended}.")
                }
            }
        };
        // 轻量方案(2026-08-27):排查指引随 status 输出自带 —— 装/更/卸
        // 失败的具体报错都在 Agents 面板任务卡片(OUTPUT_TAIL_CAP = 50 行)。
        if zh {
            Ok(format!(
                "{head}。{tail} 安装/更新/卸载失败的具体报错见 Agents 面板任务卡片的输出尾部(最后 50 行)。"
            ))
        } else {
            Ok(format!(
                "{head}. {tail} For install/update/uninstall failures, see the output tail \
                 (last 50 lines) of the task card in the Agents panel."
            ))
        }
    }

    /// install/update:白名单校验 → 委托 starter(后台执行,立即返回)。
    async fn start_action(
        &self,
        agent_id: &str,
        action: &str,
        kind: AgentActionKind,
        locale: Locale,
    ) -> Result<ToolResult, ToolError> {
        let catalog = match &self.catalog_dir {
            Some(dir) => load_catalog_from(Some(dir)),
            None => load_catalog(),
        };
        if !catalog.agents.iter().any(|a| a.id == agent_id) {
            return Err(unknown_agent_err(agent_id, locale));
        }
        // 错误(含单任务闸占用)原样透传给模型,LLM 可向用户转述。
        self.starter
            .start(agent_id, kind)
            .await
            .map_err(ToolError::Execution)?;
        Ok(ToolResult {
            output: if locale.is_zh() {
                format!(
                    "已在后台开始{action} {agent_id}。完成后用户会看到通知;\
                     在此之前不要反复重试(同一时间只允许一个任务),\
                     稍后可用 action=\"status\" 查询结果。\
                     若失败,详情在 Agents 面板的任务卡片里(含输出尾部最后 50 行),\
                     引导用户去那里排查;不要改用 run_shell 自行安装(会被安全门禁拦截)。",
                )
            } else {
                format!(
                    "Started {action} for {agent_id} in the background. The user will see a \
                     notification when it finishes; do not retry repeatedly before then (only \
                     one task may run at a time) — check the result later with \
                     action=\"status\". If it fails, details are in the task card of the Agents \
                     panel (including the last 50 lines of the output tail); guide the user \
                     there. Do not switch to run_shell to install it yourself (it will be \
                     blocked by the safety gates).",
                )
            },
            metadata: Some(json!({ "started": true, "agent_id": agent_id, "action": action })),
        })
    }
}

fn unknown_agent_err(agent_id: &str, locale: Locale) -> ToolError {
    ToolError::InvalidArgs(if locale.is_zh() {
        format!("agent_manage: catalog 里没有 agent '{agent_id}' — 先用 agents 面板或文档确认 id")
    } else {
        format!(
            "agent_manage: agent '{agent_id}' is not in the catalog — confirm the id via the \
             Agents panel or the docs first"
        )
    })
}

#[async_trait]
impl Tool for AgentManageTool {
    fn name(&self) -> &str {
        "agent_manage"
    }

    fn description(&self, locale: Locale) -> Cow<'_, str> {
        Cow::Borrowed(if locale.is_zh() {
            "查询/安装/更新/卸载编程 agent(claude-code / kimi-code / opencode 等,catalog 白名单内)。\
             action=\"status\" 查是否已装与版本;action=\"install\" / \"update\" / \"uninstall\" 在后台执行\
             官方安装/更新/卸载(**仅当用户明确要求时才调用**,不要主动替用户装/卸),完成时用户会收到\
             通知,之后可用 status 复查。npm、brew 和 Kaya 托管的官方 Codex 发行包通过归属校验后可卸载。\
             script 安装按官方文档手动卸载。\
             base_url / model / api_key 等细粒度配置用 agent_config,\
             API key 让用户去设置面板填。agent_id 不在白名单会被拒绝。"
        } else {
            "Query/install/update/uninstall coding agents (claude-code / kimi-code / opencode etc., \
             within the catalog whitelist). action=\"status\" checks whether one is installed and \
             its version; action=\"install\" / \"update\" / \"uninstall\" run the official \
             install/update/uninstall in the background (**call these only when the user \
             explicitly asks** — never install/uninstall on your own initiative); the user gets a \
             notification on completion, and you can re-check with status afterwards. Before \
             uninstalling, ownership is verified for npm and brew installs and official Codex releases managed by Kaya. \
             Guide users to the official instructions for manually removing script installs. \
             Fine-grained configuration such as base_url / model / api_key goes through \
             agent_config, and API keys are filled in by the user in the Settings panel. \
             An agent_id outside the whitelist is rejected."
        })
    }

    fn parameters_schema(&self, locale: Locale) -> Value {
        // zh 参数文案逐字节锁定;en 为对应译文(action 值 / agent id 保持 code 形态)。
        if locale.is_zh() {
            json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["status", "install", "update", "uninstall"],
                        "description": "\"status\" = 查询安装状态与可用方式;\"install\" / \"update\" / \"uninstall\" = 后台安装/更新/卸载(仅用户明确要求时)"
                    },
                    "agent_id": {
                        "type": "string",
                        "description": "catalog 白名单内的 agent id,如 claude-code / kimi-code / opencode"
                    }
                },
                "required": ["action", "agent_id"]
            })
        } else {
            json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["status", "install", "update", "uninstall"],
                        "description": "\"status\" = query install status and available methods; \"install\" / \"update\" / \"uninstall\" = background install/update/uninstall (only when the user explicitly asks)"
                    },
                    "agent_id": {
                        "type": "string",
                        "description": "agent id within the catalog whitelist, e.g. claude-code / kimi-code / opencode"
                    }
                },
                "required": ["action", "agent_id"]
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
        match args.action.as_str() {
            "status" => {
                let agent_id = args.agent_id.clone();
                let catalog_dir = self.catalog_dir.clone();
                let bundle_dirs = self.bundle_dirs.clone();
                let toolchain_probe = self.toolchain_probe.clone();
                // N1 原则(同 src-tauri agents_list 的 review 修复):detect
                // 会同步跑 `--version` 子进程(最坏 2s 超时),首次还要等
                // 登录 shell PATH 快照 —— 阻塞调用不得占用 tokio worker,
                // 整体搬进 spawn_blocking(closure move 所需数据,不带引用)。
                let raw = tokio::task::spawn_blocking(move || {
                    Self::status_text(
                        catalog_dir.as_ref(),
                        bundle_dirs.as_deref(),
                        toolchain_probe.as_ref(),
                        &agent_id,
                        locale,
                    )
                })
                .await
                .map_err(|e| {
                    ToolError::Execution(format!("agent_manage status join error: {e}"))
                })??;
                // 输出 scrub 兜底(与 agent_config read 同款):状态文本本身
                // 不含 secret,但 PRIVACY.md 声明「照常过 output scrub」,
                // 实现必须兑现声明。
                let level = *self.scrub_level.lock().await;
                let output = scrub_text(&raw, level).text;
                Ok(ToolResult {
                    output,
                    metadata: Some(json!({ "queried": args.agent_id })),
                })
            }
            // 只读模式拦截全部变更动作（仅保留 status 查询）。
            action @ ("install" | "update" | "uninstall")
                if super::is_read_only_mutations_blocked() =>
            {
                Err(super::read_only_mutation_denied(
                    "agent_manage",
                    action,
                    locale,
                ))
            }
            // action 展示词按 locale:zh「安装/更新/卸载」,en 用英文动词。
            "install" => {
                let word = if locale.is_zh() { "安装" } else { "install" };
                self.start_action(&args.agent_id, word, AgentActionKind::Install, locale)
                    .await
            }
            "update" => {
                let word = if locale.is_zh() { "更新" } else { "update" };
                self.start_action(&args.agent_id, word, AgentActionKind::Update, locale)
                    .await
            }
            "uninstall" => {
                let word = if locale.is_zh() {
                    "卸载"
                } else {
                    "uninstall"
                };
                self.start_action(&args.agent_id, word, AgentActionKind::Uninstall, locale)
                    .await
            }
            other => Err(ToolError::InvalidArgs(if locale.is_zh() {
                format!(
                    "agent_manage: 未知 action '{other}' — 只支持 \"status\" / \"install\" / \"update\" / \"uninstall\""
                )
            } else {
                format!(
                    "agent_manage: unknown action '{other}' — only \"status\" / \"install\" / \"update\" / \"uninstall\" are supported"
                )
            })),
        }
    }
}

// ─── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::tool_registry::dummy_abort_rx;

    /// mock starter:记录 (agent_id, kind) 委托;可预设错误(如单任务闸占用)。
    #[derive(Default)]
    struct MockStarter {
        calls: std::sync::Mutex<Vec<(String, AgentActionKind)>>,
        err: Option<String>,
    }

    impl MockStarter {
        fn busy() -> Self {
            Self {
                err: Some("another agent install/update/uninstall task is already running".into()),
                ..Default::default()
            }
        }
    }

    #[async_trait]
    impl AgentActionStarter for MockStarter {
        async fn start(&self, agent_id: &str, kind: AgentActionKind) -> Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push((agent_id.to_string(), kind));
            match &self.err {
                Some(e) => Err(e.clone()),
                None => Ok(()),
            }
        }
    }

    /// tempdir fake home:写一个 agents.d 覆盖条目,detect 命令指向确定
    /// 不存在的二进制(status 未装路径不依赖开发机真实环境);另写一个
    /// 用 /bin/echo 冒充版本的「已装」条目(检测确定:echo 必在 PATH,
    /// version_args 即输出文本)。bundle_dirs 注入空切片,不读真实盘面。
    /// 工具链快照同样注入确定性值:prefix 下造 bin/{npm,installed-fake}
    /// 与 lib/node_modules/@example/installed-fake,sibling 与归属判定
    /// 全部命中 —— status 的可用途径不依赖开发机是否真装了 npm。
    fn fake_tool() -> (AgentManageTool, Arc<MockStarter>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("agents.d")).unwrap();
        std::fs::write(
            dir.path().join("agents.d/fake.toml"),
            r#"
[[agents]]
id = "fake-agent"
display_name = "Fake Agent"
collaborative = false
[agents.detect]
command = "kaya-definitely-not-a-real-binary-xyz"
[agents.install]
methods = [{ kind = "npm", package = "@example/fake-agent" }]
[agents.launch]
command = "fake-agent"

[[agents]]
id = "installed-fake"
display_name = "Installed Fake"
collaborative = false
[agents.detect]
command = "echo"
version_args = ["9.8.7"]
version_regex = '(\d+\.\d+\.\d+)'
[agents.install]
methods = [{ kind = "npm", package = "@example/installed-fake" }]
[agents.launch]
command = "installed-fake"
"#,
        )
        .unwrap();
        // 确定性工具链快照的盘面:npm 与「已装的」agent bin 同目录,
        // 且该 npm 的全局目录里确实有 @example/installed-fake(update
        // 归属校验通过)。
        let tools = dir.path().join("tools");
        std::fs::create_dir_all(tools.join("bin")).unwrap();
        std::fs::create_dir_all(tools.join("lib/node_modules/@example/installed-fake")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for name in ["npm", "installed-fake"] {
                let p = tools.join("bin").join(name);
                std::fs::write(&p, "#!/bin/sh\n").unwrap();
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        #[cfg(not(unix))]
        {
            std::fs::write(tools.join("bin/npm"), "").unwrap();
            std::fs::write(tools.join("bin/installed-fake"), "").unwrap();
        }
        let probe = ToolchainProbe {
            agent_bin: Some(tools.join("bin/installed-fake")),
            path_npm: Some(tools.join("bin/npm")),
            path_brew: None,
            curl_available: false,
            windows_host: false,
        };
        let starter = Arc::new(MockStarter::default());
        let tool = AgentManageTool {
            catalog_dir: Some(dir.path().join("agents.d")),
            // 测试确定性:注入空应用束目录(生产路径是 None → 真实盘面)。
            bundle_dirs: Some(Vec::new()),
            // 测试确定性:注入快照(生产路径是 None → 逐 agent 真实探测)。
            toolchain_probe: Some(probe),
            scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Strict)),
            starter: starter.clone(),
        };
        (tool, starter, dir)
    }

    #[tokio::test]
    async fn schema_requires_action_and_agent_id() {
        let (tool, _s, _d) = fake_tool();
        let schema = tool.parameters_schema(Locale::ZhCn);
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["properties"]["action"]["enum"][0], "status");
        assert_eq!(schema["properties"]["action"]["enum"][2], "update");
        assert_eq!(schema["properties"]["action"]["enum"][3], "uninstall");
        assert_eq!(schema["required"][0], "action");
        assert_eq!(schema["required"][1], "agent_id");
        // 缺 agent_id → InvalidArgs(serde 必填校验)
        let r = tool
            .execute(json!({"action": "status"}), dummy_abort_rx(), Locale::ZhCn)
            .await;
        assert!(matches!(r, Err(ToolError::InvalidArgs(_))), "{r:?}");
        // 未知 action → InvalidArgs
        let r = tool
            .execute(
                json!({"action": "delete", "agent_id": "fake-agent"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        assert!(matches!(r, Err(ToolError::InvalidArgs(_))), "{r:?}");
    }

    #[tokio::test]
    async fn unknown_agent_rejected_for_every_action() {
        let (tool, starter, _d) = fake_tool();
        for action in ["status", "install", "update"] {
            let r = tool
                .execute(
                    json!({"action": action, "agent_id": "not-in-catalog"}),
                    dummy_abort_rx(),
                    Locale::ZhCn,
                )
                .await;
            assert!(
                matches!(r, Err(ToolError::InvalidArgs(_))),
                "action={action} 应拒绝未知 agent, got {r:?}"
            );
        }
        assert!(
            starter.calls.lock().unwrap().is_empty(),
            "被拒的调用不得触达 starter"
        );
    }

    #[tokio::test]
    async fn status_reports_not_installed_with_methods() {
        let (tool, _s, _d) = fake_tool();
        let r = tool
            .execute(
                json!({"action": "status", "agent_id": "fake-agent"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect("status should succeed");
        assert!(r.output.contains("未安装"), "got: {}", r.output);
        assert!(r.output.contains("Fake Agent"), "got: {}", r.output);
        // npm 方式渲染出的命令在输出里(本机 npm 可用时);不可用则至少
        // 给出「无可用方式」提示 —— 两种都是合法答案,只锁关键语义。
        assert!(
            r.output.contains("npm install -g") || r.output.contains("无可用安装方式"),
            "got: {}",
            r.output
        );
        // 轻量方案(2026-08-27,spec: agent-manage-skills-design):status
        // 输出必须自带失败排查指引,LLM 答「装不上怎么办」不凭记忆。
        assert!(r.output.contains("输出尾部"), "got: {}", r.output);
    }

    /// Windows CI 修复(2026-08-25)`#[cfg(unix)]` 门控:「已装」fixture
    /// 靠 detect 在 PATH 里找到 /bin/echo;Windows 的 find_on_path 是
    /// 刻意的 fail-closed 降级(见 agents::detect::find_on_path_in 头
    /// 注释),installed-fake 在 Windows 上恒为「未安装」,本用例锁的
    /// 已装态渲染在 Windows 无从谈起。
    #[cfg(unix)]
    #[tokio::test]
    async fn status_installed_lists_update_channels_not_install_cmd() {
        // review 2026-08-21 Minor:已装时输出不得再渲染「npm install -g …」
        // 安装命令(会诱导模型建议用户重装),只给更新途径短名 + update 指引。
        let (tool, _s, _d) = fake_tool();
        let r = tool
            .execute(
                json!({"action": "status", "agent_id": "installed-fake"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect("status should succeed");
        assert!(r.output.contains("已安装"), "got: {}", r.output);
        assert!(r.output.contains("9.8.7"), "got: {}", r.output);
        assert!(
            !r.output.contains("npm install"),
            "已装态不得出现安装命令: {}",
            r.output
        );
        assert!(
            r.output.contains("可用途径") && r.output.contains("update"),
            "已装态必须给更新途径与 update 指引: {}",
            r.output
        );
    }

    /// 同上(2026-08-25):依赖 echo 被 detect 为「已装」,Windows
    /// fail-closed 下落「未安装」,归属校验路径无从触发,`#[cfg(unix)]`。
    #[cfg(unix)]
    #[tokio::test]
    async fn status_update_channel_respects_ownership() {
        // 2026-08-22 review 回归:update 途径必须过归属校验 —— npm sibling
        // 在、但全局目录里没有这个包(script/brew 装的场景)时,status
        // 不得报告引擎必然拒绝的「可用途径:npm」。
        let (tool, _s, dir) = fake_tool();
        // 把归属目录拆掉:probe 其余盘面保持不变。
        let owned = dir
            .path()
            .join("tools/lib/node_modules/@example/installed-fake");
        std::fs::remove_dir_all(&owned).unwrap();
        let r = tool
            .execute(
                json!({"action": "status", "agent_id": "installed-fake"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect("status should succeed");
        assert!(
            r.output.contains("无可用更新途径"),
            "归属不通过不得列更新途径: {}",
            r.output
        );
    }

    #[tokio::test]
    async fn install_update_uninstall_delegate_to_starter() {
        let (tool, starter, _d) = fake_tool();
        for (action, _kind) in [
            ("install", AgentActionKind::Install),
            ("update", AgentActionKind::Update),
            ("uninstall", AgentActionKind::Uninstall),
        ] {
            let r = tool
                .execute(
                    json!({"action": action, "agent_id": "fake-agent"}),
                    dummy_abort_rx(),
                    Locale::ZhCn,
                )
                .await
                .expect("delegation should succeed");
            assert!(r.output.contains("后台"), "got: {}", r.output);
            assert!(
                r.output.contains("status"),
                "必须指引事后查询: {}",
                r.output
            );
            // 轻量方案(2026-08-27):后台任务失败的排查指引随输出自带。
            assert!(r.output.contains("Agents 面板"), "got: {}", r.output);
        }
        let calls = starter.calls.lock().unwrap();
        assert_eq!(
            *calls,
            vec![
                ("fake-agent".to_string(), AgentActionKind::Install),
                ("fake-agent".to_string(), AgentActionKind::Update),
                ("fake-agent".to_string(), AgentActionKind::Uninstall),
            ],
            "starter 收到的 (agent_id, kind) 必须精确委托"
        );
    }

    #[tokio::test]
    async fn starter_error_passes_through_verbatim() {
        // 单任务闸占用等错误原样透传(LLM 向用户转述),不吞、不改写。
        let dir = tempfile::tempdir().unwrap();
        let starter = Arc::new(MockStarter::busy());
        let tool = AgentManageTool {
            catalog_dir: Some(dir.path().to_path_buf()),
            bundle_dirs: Some(Vec::new()),
            toolchain_probe: None,
            scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Strict)),
            starter: starter.clone(),
        };
        // catalog_dir 指向空目录 → 只有内置 catalog,fake-agent 不存在;
        // 用内置的 claude-code 走到 starter 委托分支。
        let r = tool
            .execute(
                json!({"action": "install", "agent_id": "claude-code"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        let err = r.expect_err("busy must surface as error");
        match err {
            ToolError::Execution(msg) => assert!(
                msg.contains("already running"),
                "错误文本必须原样透传: {msg}"
            ),
            other => panic!("expected Execution error, got {other:?}"),
        }
    }

    #[test]
    fn tool_meta_is_stable() {
        let (tool, _s, _d) = fake_tool();
        assert_eq!(tool.name(), "agent_manage");
        let desc = tool.description(Locale::ZhCn).to_string();
        assert!(
            desc.contains("status")
                && desc.contains("install")
                && desc.contains("update")
                && desc.contains("uninstall")
        );
        // 「仅用户明确要求才装/更/卸」是 prompt 层硬约束的工具侧镜像,锁住。
        assert!(desc.contains("明确要求"), "{desc}");
        // 卸载的边界(归属校验 / script 不支持)写进 description,防 LLM 乱承诺。
        assert!(
            desc.contains("归属校验") && desc.contains("script"),
            "{desc}"
        );
        // 细配置分流到 agent_config,API key 引导设置面板。
        assert!(desc.contains("agent_config"), "{desc}");
        assert!(desc.contains("设置面板"), "{desc}");
    }

    // ─── 本地化(R2/R3):en 文案断言(zh 用例保持原样,见上方) ─────────

    #[test]
    fn description_en_translation() {
        let (tool, _s, _d) = fake_tool();
        let en = tool.description(Locale::En).to_string();
        assert!(en.contains("install/update/uninstall"), "{en}");
        assert!(en.contains("explicitly asks"), "{en}");
        // 「仅用户明确要求才装/更/卸」约束的 en 镜像。
        assert!(en.contains("ownership is verified"), "{en}");
        assert!(
            en.contains("official Codex releases managed by Kaya"),
            "{en}"
        );
        assert!(en.contains("script"), "{en}");
        assert!(en.contains("agent_config"), "{en}");
        assert!(en.contains("Settings panel"), "{en}");
        assert!(
            !en.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
            "en 描述应为纯英文: {en}"
        );
        let zh = tool.description(Locale::ZhCn).to_string();
        assert!(zh.contains("明确要求") && zh.contains("归属校验"), "{zh}");
        assert!(zh.contains("Kaya 托管的官方 Codex 发行包"), "{zh}");
        // schema 的 param 描述同样按 locale 出 zh/en(tavily/search.rs 先例)。
        let zh_schema = tool.parameters_schema(Locale::ZhCn);
        assert_eq!(
            zh_schema["properties"]["agent_id"]["description"],
            json!("catalog 白名单内的 agent id,如 claude-code / kimi-code / opencode")
        );
        let en_schema = tool.parameters_schema(Locale::En);
        assert!(en_schema["properties"]["action"]["description"]
            .as_str()
            .unwrap()
            .contains("only when the user explicitly asks"));
        assert!(en_schema["properties"]["agent_id"]["description"]
            .as_str()
            .unwrap()
            .contains("catalog whitelist"));
    }

    #[tokio::test]
    async fn status_not_installed_en() {
        let (tool, _s, _d) = fake_tool();
        let r = tool
            .execute(
                json!({"action": "status", "agent_id": "fake-agent"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .expect("status should succeed");
        assert!(r.output.contains("not installed"), "got: {}", r.output);
        assert!(r.output.contains("Fake Agent"), "got: {}", r.output);
        assert!(
            r.output.contains("npm install -g") || r.output.contains("No usable install method"),
            "got: {}",
            r.output
        );
        assert!(r.output.contains("Agents panel"), "got: {}", r.output);
        assert!(r.output.contains("last 50 lines"), "got: {}", r.output);
        // zh 标签不出现在 en 输出。
        assert!(!r.output.contains("未安装"), "got: {}", r.output);
    }

    /// 已装态的 en 渲染(detect 依赖 /bin/echo,Windows 无从谈起,
    /// 与 zh 同款 `#[cfg(unix)]` 门控)。
    #[cfg(unix)]
    #[tokio::test]
    async fn status_installed_en_lists_update_channels() {
        let (tool, _s, _d) = fake_tool();
        let r = tool
            .execute(
                json!({"action": "status", "agent_id": "installed-fake"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .expect("status should succeed");
        assert!(
            r.output.contains("installed, version 9.8.7"),
            "got: {}",
            r.output
        );
        assert!(!r.output.contains("npm install"), "got: {}", r.output);
        assert!(
            r.output.contains("usable channels") && r.output.contains("update"),
            "got: {}",
            r.output
        );
    }

    #[tokio::test]
    async fn install_delegate_en_output() {
        let (tool, starter, _d) = fake_tool();
        let r = tool
            .execute(
                json!({"action": "install", "agent_id": "fake-agent"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .expect("delegation should succeed");
        assert!(r.output.contains("in the background"), "got: {}", r.output);
        assert!(
            r.output.contains("Started install for fake-agent"),
            "got: {}",
            r.output
        );
        assert!(r.output.contains("action=\"status\""), "got: {}", r.output);
        assert!(r.output.contains("Agents panel"), "got: {}", r.output);
        assert!(r.output.contains("run_shell"), "got: {}", r.output);
        assert_eq!(
            starter.calls.lock().unwrap().as_slice(),
            &[("fake-agent".to_string(), AgentActionKind::Install)]
        );
    }

    #[tokio::test]
    async fn error_messages_en() {
        let (tool, _s, _d) = fake_tool();
        let err = tool
            .execute(
                json!({"action": "status", "agent_id": "not-in-catalog"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("is not in the catalog"),
            "got: {err}"
        );
        let err = tool
            .execute(
                json!({"action": "delete", "agent_id": "fake-agent"}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown action"), "got: {err}");
    }
}
