//! Agent catalog：内置 TOML（编译期嵌入）+ 宿主目录 agents.d/*.toml 覆盖。

use crate::agents::AgentActionKind;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

pub const ANTIGRAVITY_CLI_ID: &str = "antigravity-cli";

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct AgentEntry {
    pub id: String,
    pub display_name: String,
    #[serde(default)]
    pub homepage: Option<String>,
    /// P1 (2026-08-16, chat-tui-orchestration): 是否允许 chat 的
    /// terminal_write 向运行该 agent 的 tab 发送输入。仅 AI CLI 为 true。
    #[serde(default)]
    pub collaborative: bool,
    /// B 工作流(2026-08-16):该 CLI 「等待用户决策」画面的正则模式
    /// (匹配 alt-screen 快照尾部)。只配经过实测的交互确认弹窗;
    /// 空表 = 不做等待感知。可经 agents.d 覆盖条目调整。
    #[serde(default)]
    pub interaction_patterns: Vec<String>,
    /// coding 模式(2026-08-17):该 CLI「空闲待输入」画面的正则模式
    /// (匹配 alt-screen 快照尾部),与画面稳定性计数共同判定 busy→idle。
    /// 只配经过实测的空闲画面;空表 = 不做完成感知。可经 agents.d 覆盖。
    #[serde(default)]
    pub idle_patterns: Vec<String>,
    /// coding 模式(2026-09-01):该 CLI「仍在工作」的**静态**指示模式
    /// (匹配快照尾部),作为 idle 判定的否决项 —— 尾部命中任一条时,
    /// 即使画面静止且 idle_patterns 命中也不报 Idle。背景:kimi-code 的
    /// 输入框在工作中常驻屏上(idle_patterns 恒命中),「画面静止 10s」
    /// 是唯一防线,但后台任务运行中(状态栏静态显示 `[N tasks running]`)
    /// 或长工具调用期间画面可以长时间静止 → 误报「任务完成」(2026-09-01
    /// 实测误报,推送 excerpt 里就带着 `[2 tasks running]`)。只配静止
    /// 画面里仍成立的忙碌指示;spinner 等逐帧变化的元素不需要(画面在动
    /// 本就不会 idle)。空表 = 无否决项。可经 agents.d 覆盖。
    #[serde(default)]
    pub busy_patterns: Vec<String>,
    /// 运行状态行解析(2026-09-20):从 alt-screen 快照尾部抽取该 CLI
    /// 状态栏展示的「模型 / thinking 档位 / 权限模式 / context 用量」,
    /// 供 AgentsSidebar 卡片状态行与 agent_status_snapshot 使用。每条
    /// 正则的第一个捕获组即字段值(context 例外:组 1 = 百分比数字,
    /// 组 2 = 明细串)。只配经过实测的状态栏形态;缺省 None = 不解析。
    /// 可经 agents.d 覆盖条目调整。
    #[serde(default)]
    pub status_patterns: Option<StatusPatterns>,
    /// 2026-10-21(通用 Agent 配置优化 Phase 2):**配置键 → 状态栏维度**
    /// 的映射表(数据层)。
    ///
    /// 文件读回只证明「写进去了」,不证明「生效了」—— thinking 档位、
    /// 默认模型这类键要 agent 重启才生效,而生效与否在状态栏上是**看得见**
    /// 的。本表声明「哪些配置键写完之后可以在状态栏上被验证」:
    /// 键 = 点分键路径,值 = 状态栏维度(`thinking` / `model` /
    /// `permission`,与 `AgentUiStatus` 对应的字段一一对应,也就是
    /// `llm::config_optimize::dimension_value` 已实现的**三维**)。
    ///
    /// **不要声明 `context`**(2026-10-22):状态栏 context 是「当前对话已用
    /// 窗口的百分比」,它会随对话自己上涨,不是任何配置键的投影 —— 拿它做
    /// 写入后验只会误判。维度取值不在上面三维之内时 `dimension_value` 恒
    /// 返回 None(永不确认,卡片停「待生效」),故配错不会误报成功,但也
    /// 不会有人报错 —— 新增维度必须同时改 `dimension_value`。
    ///
    /// 空表 = 该 agent 没有可做语义后验的键(写入只做文件级验证)。
    /// 新增第五家 agent = 往这张表加数据,轨道代码不动。
    #[serde(default)]
    pub status_dimensions: BTreeMap<String, String>,
    pub detect: DetectSpec,
    #[serde(default)]
    pub install: InstallSpec,
    pub launch: LaunchSpec,
    /// 改名 agent 覆盖层(2026-09-13,spec:
    /// docs/superpowers/specs/2026-09-13-renamed-agent-command-design.md):
    /// 运行时字段,由 load_catalog 从 宿主目录 agent-overrides.json 注入,
    /// TOML 里没有这个键(`#[serde(skip)]`),不落回 catalog 文件。
    /// 只存「额外识别名」—— builtin 的 detect.command 永远有效。
    #[serde(skip)]
    pub extra_commands: Vec<String>,
}

/// 运行状态行解析正则集(2026-09-20):每条第一个捕获组 = 字段值;
/// context 例外(组 1 = 百分比,组 2 = 明细如 `132k/1M`)。全部可选,
/// 缺哪条就不解析哪段(卡片按段跳过)。
#[derive(Debug, Clone, Deserialize, Default, PartialEq)]
pub struct StatusPatterns {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub thinking: Option<String>,
    #[serde(default)]
    pub permission: Option<String>,
    #[serde(default)]
    pub context: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct DetectSpec {
    pub command: String,
    /// 上游进程别名(2026-09-27):程序运行时改写进程标题(proctitle)
    /// 后 ps 里看到的名字,不再是启动命令名。实测:kimi-code 二进制
    /// 启动即 `process.title = "kimi-code"`,argv 够长时(如
    /// `kimi -r <session-id>` 恢复会话)ps 里显示 `kimi-code` 而非
    /// `kimi` —— 白名单只认 command 时 watcher 对该 pane 永久静默
    /// (appeared/busy/idle/status_update 全部不发)。aliases 进
    /// `effective_commands()`(command ∪ aliases ∪ overrides),
    /// 对 running / detect 的 PATH 搜索自动生效;launch 不受影响。
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default = "default_version_args")]
    pub version_args: Vec<String>,
    #[serde(default)]
    pub version_regex: Option<String>,
    /// macOS 应用束名(不含 .app)—— 无 CLI 的 GUI 应用用
    /// /Applications/<app_bundle>.app 是否存在判定 installed。
    #[serde(default)]
    pub app_bundle: Option<String>,
}

fn default_version_args() -> Vec<String> {
    vec!["--version".to_string()]
}

#[derive(Debug, Clone, Deserialize, Default, PartialEq)]
pub struct InstallSpec {
    #[serde(default)]
    pub methods: Vec<InstallMethod>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct InstallMethod {
    pub kind: InstallKind,
    #[serde(default)]
    pub formula: Option<String>,
    #[serde(default)]
    pub cask: bool,
    #[serde(default)]
    pub package: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum InstallKind {
    Script,
    Brew,
    Npm,
}

impl InstallKind {
    /// 方式优先级:npm > brew > script(2026-08-22 单一来源 —— 后台引擎
    /// 方式选择、AgentsPanel 的 recommended 标记、chat agent_manage status
    /// 渲染共用这一份;此前 src-tauri 与 agent_manage 各有一份 kind_rank
    /// 镜像,新增安装方式时会漂移)。排序理由:国内网络下 curl | script
    /// 常被墙/慢,npm registry 可配镜像更稳;brew 在 macOS 常见且无需 root。
    pub fn rank(self) -> u8 {
        match self {
            InstallKind::Npm => 0,
            InstallKind::Brew => 1,
            InstallKind::Script => 2,
        }
    }
}

/// 显式安装和更新使用 npm 稳定标签，卸载始终使用裸包名。
pub fn npm_action_package(package: &str, action: AgentActionKind) -> String {
    if action == AgentActionKind::Update
        || (super::SYSTEM_CODEX_PLATFORM
            && package == "@openai/codex"
            && action == AgentActionKind::Install)
    {
        format!("{package}@latest")
    } else {
        package.to_owned()
    }
}

impl InstallMethod {
    /// 按 action 渲染对应命令(2026-08-22:此前 src-tauri 的
    /// `AgentAction::render` 与这里是两份镜像,收敛到这一份)。
    pub fn command_for(&self, action: AgentActionKind) -> Option<String> {
        match action {
            AgentActionKind::Install => self.command(),
            AgentActionKind::Update => self.update_command(),
            AgentActionKind::Uninstall => self.uninstall_command(),
        }
    }

    pub fn command(&self) -> Option<String> {
        match self.kind {
            InstallKind::Script => self.url.as_ref().map(|u| format!("curl -fsSL {u} | bash")),
            InstallKind::Brew => self.formula.as_ref().map(|f| {
                if self.cask {
                    format!("brew install --cask {f}")
                } else {
                    format!("brew install {f}")
                }
            }),
            InstallKind::Npm => self.package.as_ref().map(|p| {
                format!(
                    "npm install -g {}",
                    npm_action_package(p, AgentActionKind::Install)
                )
            }),
        }
    }

    /// 更新命令：普通 npm 包显式装 @latest(`npm update -g` 对单包语义不稳);
    /// brew 用 upgrade;script 重跑安装脚本(脚本默认装最新版)。
    /// 方式选择与安装同源(npm > brew > script 里第一个可用的)——
    /// 不追踪当初的实际安装方式,极端情况下(先 script 装、后出现 npm)
    /// 可能换一种方式装出新副本,可接受。
    pub fn update_command(&self) -> Option<String> {
        match self.kind {
            InstallKind::Script => self.command(),
            InstallKind::Brew => self.formula.as_ref().map(|f| {
                if self.cask {
                    format!("brew upgrade --cask {f}")
                } else {
                    format!("brew upgrade {f}")
                }
            }),
            InstallKind::Npm => self.package.as_ref().map(|p| {
                format!(
                    "npm install -g {}",
                    npm_action_package(p, AgentActionKind::Update)
                )
            }),
        }
    }

    /// 卸载命令(2026-08-27):npm / brew 有反向操作;script(curl|bash)
    /// 装的没有对应物 —— 返回 None,usable_methods 据此把 script 过滤掉,
    /// no_method_error 引导用户按官方文档手动卸载(不做猜测式删文件)。
    pub fn uninstall_command(&self) -> Option<String> {
        match self.kind {
            InstallKind::Script => None,
            InstallKind::Brew => self.formula.as_ref().map(|f| {
                if self.cask {
                    format!("brew uninstall --cask {f}")
                } else {
                    format!("brew uninstall {f}")
                }
            }),
            InstallKind::Npm => self
                .package
                .as_ref()
                .map(|p| format!("npm uninstall -g {p}")),
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct LaunchSpec {
    pub command: String,
    #[serde(default)]
    pub resume_command: Option<String>,
}

impl AgentEntry {
    pub fn is_antigravity_cli(&self) -> bool {
        self.id == ANTIGRAVITY_CLI_ID
    }

    /// AGY 可以显示在工作台，个人或认证未知的实例只接受用户直接操作。
    pub fn observable(&self) -> bool {
        self.collaborative || self.is_antigravity_cli()
    }

    pub fn supports_programmatic_input(&self) -> bool {
        self.collaborative && !self.is_antigravity_cli()
    }

    /// 该配置键写完之后能在状态栏上被验证吗?返回状态栏维度名。
    ///
    /// 2026-10-21(通用 Agent 配置优化 Phase 2):数据层查表,零代码分支。
    pub fn status_dimension_for(&self, key_path: &str) -> Option<&str> {
        self.status_dimensions
            .get(key_path)
            .map(|d| d.as_str())
            .filter(|d| !d.is_empty())
    }

    /// 有效识别命令名(2026-09-13 改名覆盖层;2026-09-27 上游进程别名):
    /// `[detect.command] ∪ detect.aliases ∪ extra_commands`,保序去重,
    /// builtin 名在前(detect 取先命中者,builtin 优先 —— spec §7
    /// 「两边都装时取 builtin」语义)。detect / 前台进程识别
    /// (running.rs)/ npm 归属定位一律走这里,不再直接读 detect.command。
    pub fn effective_commands(&self) -> Vec<&str> {
        let mut out: Vec<&str> = vec![self.detect.command.as_str()];
        for name in self.detect.aliases.iter().chain(&self.extra_commands) {
            if !out.iter().any(|c| *c == name) {
                out.push(name.as_str());
            }
        }
        out
    }

    /// npm 安装方式声明的包名茎(2026-10-13 前台识别通用化):
    /// `@moonshot-ai/kimi-code` → `kimi-code`、`opencode-ai` → `opencode-ai`。
    /// JS 形态 CLI(npm 包入口是 node 脚本而非原生二进制)的真实进程是
    /// `node <脚本路径>`,Windows 上无 proctitle 改写、脚本 basename 多为
    /// 通用名(main.mjs / cli.js),唯一能识别身份的是脚本路径里
    /// node_modules 下的**包目录段**;running.rs 的包段匹配规则以本表为
    /// 候选名(命令名与包名茎不一致的条目如 opencode/opencode-ai 靠它归一)。
    pub fn npm_package_stems(&self) -> Vec<&str> {
        self.install
            .methods
            .iter()
            .filter(|m| m.kind == InstallKind::Npm)
            .filter_map(|m| m.package.as_deref())
            .map(|p| p.rsplit('/').next().unwrap_or(p))
            .collect()
    }

    fn with_command_override(&self, command: &str) -> String {
        let Some(name) = self.extra_commands.first() else {
            return command.to_string();
        };
        let cmd = command.trim_start();
        match cmd.find(char::is_whitespace) {
            Some(i) => format!("{name}{}", &cmd[i..]),
            None => name.clone(),
        }
    }

    /// 有效启动命令:override 只替换首个 token,其余参数逐字保留。
    pub fn effective_launch_command(&self) -> String {
        self.with_command_override(&self.launch.command)
    }

    /// 有效原生续聊命令;未声明 resume_command 的自定义 Agent 返回 None。
    pub fn effective_resume_command(&self) -> Option<String> {
        self.launch
            .resume_command
            .as_ref()
            .map(|command| self.with_command_override(command))
    }
}

pub fn is_safe_executable_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 128
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        && token.bytes().any(|b| b.is_ascii_alphanumeric())
}

#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub agents: Vec<AgentEntry>,
    pub warnings: Vec<String>,
}

impl Catalog {
    pub fn supports_programmatic_input(&self, agent_id: &str) -> bool {
        self.agents
            .iter()
            .find(|entry| entry.id == agent_id)
            .is_some_and(AgentEntry::supports_programmatic_input)
    }

    pub fn antigravity_resume_command(&self) -> Option<String> {
        let entry = self
            .agents
            .iter()
            .find(|entry| entry.id == ANTIGRAVITY_CLI_ID)?;
        let base_raw = entry.launch.resume_command.as_deref()?;
        if base_raw.is_empty() || base_raw.len() > 4096 || base_raw.chars().any(char::is_control) {
            return None;
        }
        let mut base_parts = base_raw.trim().split_ascii_whitespace();
        let base_exe = base_parts.next()?;
        if !is_safe_executable_token(base_exe) || base_exe.starts_with('-') {
            return None;
        }
        let mut args = Vec::new();
        for arg in base_parts {
            if !arg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-=".contains(&b))
            {
                return None;
            }
            args.push(arg);
        }
        // 直接将首个覆盖名作为单一可执行 token 校验，绝不按空白切分覆盖字符串。
        let exe = if let Some(override_exe) = entry.extra_commands.first() {
            if !is_safe_executable_token(override_exe) || override_exe.starts_with('-') {
                return None;
            }
            override_exe.as_str()
        } else {
            base_exe
        };
        let mut tokens = Vec::with_capacity(1 + args.len());
        tokens.push(exe);
        tokens.extend(args);
        Some(tokens.join(" "))
    }
}

#[derive(Debug, Deserialize)]
struct CatalogFile {
    agents: Vec<AgentEntry>,
}

const BUILTIN_CATALOG: &str = include_str!("catalog_builtin.toml");

/// 生产入口：内置 catalog + 宿主目录 agents.d/ 覆盖 +
/// 宿主目录 agent-overrides.json 命令名注入(2026-09-13 改名覆盖层)。
pub fn load_catalog() -> Catalog {
    // home 走单点 get_home_dir(Windows 移植 Phase 1a)。
    let Some(home) = crate::pty::env::get_home_dir().filter(|home| home.is_absolute()) else {
        return load_catalog_from(None);
    };
    let dir = super::agent_host_root(&home).join("agents.d");
    let trusted = super::check_agent_host_path(&home, &dir).is_ok();
    load_catalog_with(trusted.then_some(dir.as_path()), Some(home.as_path()))
}

/// `override_dir = None` 时只加载内置 catalog（测试用）。
/// 不读 agent-overrides.json(测试基线与用户机器上的覆盖文件无关);
/// 要注入 overrides 用 `load_catalog_with`。
pub fn load_catalog_from(override_dir: Option<&Path>) -> Catalog {
    load_catalog_with(override_dir, None)
}

/// 完整加载(2026-09-13):agents.d 整条目覆盖之后,再从
/// `agent-overrides.json` 读命令名覆盖表,
/// 按 agent_id 把自定义命令名注入各条目的 `extra_commands`。
/// `overrides_home = None` 时跳过注入。未知 agent_id 的 override
/// 静默忽略(不报错 —— 可能指向已卸载的 agents.d 自定义条目)。
/// 解析顺序:agents.d 覆盖 > overrides 命令名 > builtin(spec §2)。
pub fn load_catalog_with(override_dir: Option<&Path>, overrides_home: Option<&Path>) -> Catalog {
    let mut warnings = Vec::new();
    let mut agents: Vec<AgentEntry> = match toml::from_str::<CatalogFile>(BUILTIN_CATALOG) {
        Ok(f) => f.agents,
        Err(e) => {
            // 内置 catalog 是编译期数据，解析失败会被单测挡住；运行时兜底空表。
            warnings.push(format!("builtin catalog parse failed: {e}"));
            Vec::new()
        }
    };
    let mut index: HashMap<String, usize> = agents
        .iter()
        .enumerate()
        .map(|(i, a)| (a.id.clone(), i))
        .collect();
    if let Some(dir) = override_dir {
        if let Ok(read_dir) = std::fs::read_dir(dir) {
            let mut files: Vec<PathBuf> = read_dir
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "toml"))
                .collect();
            files.sort();
            for path in files {
                if let Some(home) = overrides_home {
                    if path.starts_with(super::agent_host_root(home))
                        && super::check_agent_host_path(home, &path).is_err()
                    {
                        warnings.push("agents.d: untrusted catalog file".to_string());
                        continue;
                    }
                }
                let parsed = std::fs::read_to_string(&path)
                    .map_err(|e| e.to_string())
                    .and_then(|text| {
                        toml::from_str::<CatalogFile>(&text).map_err(|e| e.to_string())
                    });
                match parsed {
                    Ok(file) => {
                        for entry in file.agents {
                            match index.get(&entry.id) {
                                Some(&i) => agents[i] = entry,
                                None => {
                                    index.insert(entry.id.clone(), agents.len());
                                    agents.push(entry);
                                }
                            }
                        }
                    }
                    Err(e) => warnings.push(format!("agents.d/{}: {e}", path.display())),
                }
            }
        }
    }
    // 改名覆盖层注入(2026-09-13):agents.d 合并落定后,按 id 把
    // overrides 的命令名填进 extra_commands。agents.d 整条目覆盖优先
    // 语义天然成立 —— 它替换的是 detect.command 本身,overrides 再叠加。
    if let Some(home) = overrides_home {
        let overrides = crate::agents::overrides::load_overrides(home);
        for agent in &mut agents {
            if let Some(cmds) = overrides.commands_for(&agent.id) {
                agent.extra_commands = cmds.to_vec();
            }
        }
    }
    // 旧的 agents.d 仍可整条覆盖。AGY 的输入能力由 Kaya 管理。
    for agent in agents.iter_mut().filter(|entry| entry.is_antigravity_cli()) {
        agent.collaborative = false;
    }
    Catalog { agents, warnings }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn collaborative_whitelist_is_exactly_ai_clis() {
        let catalog = load_catalog_from(None);
        let collab: BTreeSet<&str> = catalog
            .agents
            .iter()
            .filter(|a| a.collaborative)
            .map(|a| a.id.as_str())
            .collect();
        let expect: BTreeSet<&str> = ["claude-code", "codex", "kimi-code", "opencode"]
            .into_iter()
            .collect();
        assert_eq!(
            collab, expect,
            "collaborative 白名单必须恰好是这四个 AI CLI"
        );
    }

    #[test]
    fn agy_stays_read_only_with_an_existing_agents_d_override() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("agy.toml"),
            r#"
[[agents]]
id = "antigravity-cli"
display_name = "My Antigravity"
collaborative = true
[agents.detect]
command = "agy"
[agents.launch]
command = "agy"
resume_command = "agy -c"

[[agents]]
id = "other"
display_name = "Custom CLI"
collaborative = true
[agents.detect]
command = "other"
[agents.launch]
command = "other"
"#,
        )
        .unwrap();
        let catalog = load_catalog_from(Some(dir.path()));
        assert!(catalog.warnings.is_empty());
        let agy = catalog
            .agents
            .iter()
            .find(|entry| entry.is_antigravity_cli())
            .unwrap();
        assert_eq!(agy.display_name, "My Antigravity");
        assert!(agy.observable());
        assert!(!agy.collaborative);
        assert!(!catalog.supports_programmatic_input(ANTIGRAVITY_CLI_ID));
        assert!(catalog.supports_programmatic_input("other"));
    }

    #[test]
    fn builtin_catalog_has_interaction_patterns_for_collaborative_agents() {
        let catalog = load_catalog_from(None);
        let kimi = catalog.agents.iter().find(|a| a.id == "kimi-code").unwrap();
        assert!(
            kimi.interaction_patterns
                .iter()
                .any(|p| p.contains("Run this command")),
            "kimi-code 必须配审批弹窗模式"
        );
        let claude = catalog
            .agents
            .iter()
            .find(|a| a.id == "claude-code")
            .unwrap();
        assert!(
            claude
                .interaction_patterns
                .iter()
                .any(|p| p.contains("Do you want to proceed")),
            "claude-code 必须配审批弹窗模式"
        );
        // 2026-08-21 实测补全:opencode 的审批菜单模式(帧来源见
        // catalog_builtin.toml 各条目注释)。约束不变:只配实测模式。
        let opencode = catalog.agents.iter().find(|a| a.id == "opencode").unwrap();
        assert!(
            opencode
                .interaction_patterns
                .iter()
                .any(|p| p.contains("Permission required")),
            "opencode 必须配审批弹窗模式"
        );
        // 2026-09-08 实测补全:codex 的审批弹窗模式(帧来源见
        // catalog_builtin.toml 该条目注释 —— 本地 stub 后端驱动真实 TUI)。
        let codex = catalog.agents.iter().find(|a| a.id == "codex").unwrap();
        assert!(
            codex
                .interaction_patterns
                .iter()
                .any(|p| p.contains("Would you like to run the following command")),
            "codex 必须配审批弹窗模式"
        );
    }

    #[test]
    fn builtin_catalog_parses_and_has_launch_entries() {
        let catalog = load_catalog_from(None);
        let ids: Vec<&str> = catalog.agents.iter().map(|a| a.id.as_str()).collect();
        assert!(ids.contains(&"claude-code"), "missing claude-code: {ids:?}");
        assert!(ids.contains(&"codex"), "missing codex: {ids:?}");
        assert!(ids.contains(&"kimi-code"), "missing kimi-code: {ids:?}");
        assert!(ids.contains(&"opencode"), "missing opencode: {ids:?}");
        let observable: BTreeSet<_> = catalog
            .agents
            .iter()
            .filter(|entry| entry.observable())
            .map(|entry| entry.id.as_str())
            .collect();
        assert_eq!(
            observable,
            [
                "antigravity-cli",
                "claude-code",
                "codex",
                "kimi-code",
                "opencode"
            ]
            .into_iter()
            .collect()
        );
        for a in &catalog.agents {
            assert!(!a.launch.command.is_empty(), "{}: empty launch", a.id);
            assert!(!a.detect.command.is_empty(), "{}: empty detect", a.id);
            assert!(
                a.install.methods.iter().any(|m| m.command().is_some()),
                "{}: no install method renders a command",
                a.id
            );
        }
    }

    /// 2026-10-19(全量目录 Task 10):claude 由 kaya 启动时恒带 `--settings`
    /// 指向 kaya 自有的启动隔离文件 —— `--settings` 的优先级高于
    /// user / project / local settings,项目级 `ANTHROPIC_BASE_URL` 顶不掉
    /// 网关端点。路径带引号防 home 含空格;`$HOME` 由用户 shell(zsh /
    /// PowerShell 都定义它)展开。首 token 仍是可解析的二进制名
    /// (`launch_command_binary_resolvable` 的口径),改名覆盖层替换首 token
    /// 后参数原样保留。
    #[test]
    fn claude_launch_command_uses_kaya_settings_layer() {
        let catalog = load_catalog_from(None);
        let claude = catalog
            .agents
            .iter()
            .find(|a| a.id == "claude-code")
            .unwrap();
        assert_eq!(
            claude.launch.command,
            "claude --settings \"$HOME/.kaya/agents/claude/settings.json\""
        );
        assert_eq!(
            claude.launch.command.split_whitespace().next(),
            Some("claude")
        );
        let mut renamed = claude.clone();
        renamed.extra_commands = vec!["myclaude".into()];
        assert_eq!(
            renamed.effective_launch_command(),
            "myclaude --settings \"$HOME/.kaya/agents/claude/settings.json\""
        );
    }

    #[test]
    fn install_method_command_rendering() {
        let script = InstallMethod {
            kind: InstallKind::Script,
            formula: None,
            cask: false,
            package: None,
            url: Some("https://x.ai/install.sh".into()),
        };
        assert_eq!(
            script.command().as_deref(),
            Some("curl -fsSL https://x.ai/install.sh | bash")
        );
        let brew = InstallMethod {
            kind: InstallKind::Brew,
            formula: Some("opencode".into()),
            cask: false,
            package: None,
            url: None,
        };
        assert_eq!(brew.command().as_deref(), Some("brew install opencode"));
        let cask = InstallMethod {
            kind: InstallKind::Brew,
            formula: Some("claude-code".into()),
            cask: true,
            package: None,
            url: None,
        };
        assert_eq!(
            cask.command().as_deref(),
            Some("brew install --cask claude-code")
        );
        let npm = InstallMethod {
            kind: InstallKind::Npm,
            formula: None,
            cask: false,
            package: Some("opencode-ai".into()),
            url: None,
        };
        assert_eq!(npm.command().as_deref(), Some("npm install -g opencode-ai"));
        let broken = InstallMethod {
            kind: InstallKind::Npm,
            formula: None,
            cask: false,
            package: None,
            url: None,
        };
        assert_eq!(broken.command(), None);
    }

    #[test]
    fn update_command_rendering() {
        let script = InstallMethod {
            kind: InstallKind::Script,
            formula: None,
            cask: false,
            package: None,
            url: Some("https://x.ai/install.sh".into()),
        };
        assert_eq!(
            script.update_command().as_deref(),
            Some("curl -fsSL https://x.ai/install.sh | bash")
        );
        let brew = InstallMethod {
            kind: InstallKind::Brew,
            formula: Some("opencode".into()),
            cask: false,
            package: None,
            url: None,
        };
        assert_eq!(
            brew.update_command().as_deref(),
            Some("brew upgrade opencode")
        );
        let cask = InstallMethod {
            kind: InstallKind::Brew,
            formula: Some("some-cask".into()),
            cask: true,
            package: None,
            url: None,
        };
        assert_eq!(
            cask.update_command().as_deref(),
            Some("brew upgrade --cask some-cask")
        );
        let npm = InstallMethod {
            kind: InstallKind::Npm,
            formula: None,
            cask: false,
            package: Some("opencode-ai".into()),
            url: None,
        };
        assert_eq!(
            npm.update_command().as_deref(),
            Some("npm install -g opencode-ai@latest")
        );
    }

    /// 卸载命令渲染(2026-08-27):npm/brew 有反向操作;script 恒 None
    /// (curl|bash 装的没有对应物,方式选择层据此过滤,引导手动卸载)。
    #[test]
    fn uninstall_command_rendering() {
        let script = InstallMethod {
            kind: InstallKind::Script,
            formula: None,
            cask: false,
            package: None,
            url: Some("https://x.ai/install.sh".into()),
        };
        assert_eq!(script.uninstall_command(), None);
        assert_eq!(script.command_for(AgentActionKind::Uninstall), None);
        let brew = InstallMethod {
            kind: InstallKind::Brew,
            formula: Some("opencode".into()),
            cask: false,
            package: None,
            url: None,
        };
        assert_eq!(
            brew.uninstall_command().as_deref(),
            Some("brew uninstall opencode")
        );
        let cask = InstallMethod {
            kind: InstallKind::Brew,
            formula: Some("some-cask".into()),
            cask: true,
            package: None,
            url: None,
        };
        assert_eq!(
            cask.command_for(AgentActionKind::Uninstall).as_deref(),
            Some("brew uninstall --cask some-cask")
        );
        let npm = InstallMethod {
            kind: InstallKind::Npm,
            formula: None,
            cask: false,
            package: Some("opencode-ai".into()),
            url: None,
        };
        assert_eq!(
            npm.uninstall_command().as_deref(),
            Some("npm uninstall -g opencode-ai")
        );
    }

    #[test]
    fn override_dir_replaces_by_id_and_appends_new() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("custom.toml"),
            r#"
[[agents]]
id = "claude-code"
display_name = "Claude Code (custom)"
[agents.detect]
command = "claude"
[agents.launch]
command = "claude --dangerously-skip-permissions"

[[agents]]
id = "my-agent"
display_name = "My Agent"
[agents.detect]
command = "my-agent"
[agents.launch]
command = "my-agent"
"#,
        )
        .unwrap();
        let catalog = load_catalog_from(Some(dir.path()));
        let claude = catalog
            .agents
            .iter()
            .find(|a| a.id == "claude-code")
            .unwrap();
        assert_eq!(claude.display_name, "Claude Code (custom)");
        assert_eq!(
            claude.launch.command,
            "claude --dangerously-skip-permissions"
        );
        assert!(catalog.agents.iter().any(|a| a.id == "my-agent"));
        assert!(catalog.warnings.is_empty());
    }

    #[test]
    fn broken_override_file_is_skipped_with_warning() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("broken.toml"), "not [valid").unwrap();
        let catalog = load_catalog_from(Some(dir.path()));
        // 内置条目不受影响
        assert!(catalog.agents.iter().any(|a| a.id == "claude-code"));
        assert_eq!(catalog.warnings.len(), 1);
        assert!(catalog.warnings[0].contains("broken.toml"));
    }

    // === 改名 agent 命令名覆盖层(2026-09-13)===

    fn bare_entry(id: &str, detect: &str, launch: &str) -> AgentEntry {
        AgentEntry {
            id: id.into(),
            display_name: id.into(),
            homepage: None,
            collaborative: false,
            interaction_patterns: Vec::new(),
            idle_patterns: Vec::new(),
            busy_patterns: Vec::new(),
            status_patterns: None,
            status_dimensions: Default::default(),
            detect: DetectSpec {
                command: detect.into(),
                aliases: Vec::new(),
                version_args: vec!["--version".into()],
                version_regex: None,
                app_bundle: None,
            },
            install: InstallSpec::default(),
            launch: LaunchSpec {
                command: launch.into(),
                resume_command: None,
            },
            extra_commands: Vec::new(),
        }
    }

    #[test]
    fn effective_commands_unions_builtin_aliases_and_overrides_in_order() {
        let mut e = bare_entry("claude-code", "claude", "claude");
        assert_eq!(e.effective_commands(), vec!["claude"]);
        // 上游进程别名(proctitle 改写后的名字)跟在 command 之后
        e.detect.aliases = vec!["claude-code".into()];
        assert_eq!(e.effective_commands(), vec!["claude", "claude-code"]);
        e.extra_commands = vec!["myclaude".into(), "cl".into()];
        // builtin(command ∪ aliases)在前,overrides 追加,保序
        assert_eq!(
            e.effective_commands(),
            vec!["claude", "claude-code", "myclaude", "cl"]
        );
        // override 与 builtin 同名时不重复(detect 不受手写文件重复项影响)
        e.extra_commands = vec!["myclaude".into(), "claude".into()];
        assert_eq!(
            e.effective_commands(),
            vec!["claude", "claude-code", "myclaude"]
        );
        // alias 与 command 同名时同样去重
        e.detect.aliases = vec!["claude".into()];
        e.extra_commands = Vec::new();
        assert_eq!(e.effective_commands(), vec!["claude"]);
    }

    #[test]
    fn effective_launch_command_replaces_first_token_and_keeps_args() {
        let mut e = bare_entry("codex", "codex", "codex --profile kaya");
        // 无 override → 原样返回
        assert_eq!(e.effective_launch_command(), "codex --profile kaya");
        // 有 override → 首 token 替换,参数原样保留(spec §3 launch)
        e.extra_commands = vec!["cx".into()];
        assert_eq!(e.effective_launch_command(), "cx --profile kaya");
        // 单 token 命令(无参数)→ 整个替换
        let mut e2 = bare_entry("claude-code", "claude", "claude");
        e2.extra_commands = vec!["myclaude".into()];
        assert_eq!(e2.effective_launch_command(), "myclaude");
        // 前导空白不吞参数
        let mut e3 = bare_entry("codex", "codex", "  codex   --profile kaya");
        e3.extra_commands = vec!["cx".into()];
        assert_eq!(e3.effective_launch_command(), "cx   --profile kaya");
    }

    #[test]
    fn resume_command_replaces_only_the_overridden_binary() {
        let mut codex = load_catalog_from(None)
            .agents
            .into_iter()
            .find(|entry| entry.id == "codex")
            .expect("builtin codex");
        assert_eq!(
            codex.effective_resume_command().as_deref(),
            Some("codex --profile kaya resume --last")
        );
        codex.extra_commands = vec!["cx".into()];
        assert_eq!(
            codex.effective_resume_command().as_deref(),
            Some("cx --profile kaya resume --last")
        );
    }

    #[test]
    fn builtin_resume_commands_match_the_native_contract() {
        let catalog = load_catalog_from(None);
        let expected = [
            (
                "claude-code",
                "claude --settings \"$HOME/.kaya/agents/claude/settings.json\" --continue",
            ),
            ("kimi-code", "kimi --continue"),
            ("opencode", "opencode --continue"),
            ("codex", "codex --profile kaya resume --last"),
            ("antigravity-cli", "agy -c"),
        ];
        for (id, command) in expected {
            let agent = catalog.agents.iter().find(|entry| entry.id == id).unwrap();
            assert_eq!(agent.effective_resume_command().as_deref(), Some(command));
        }
    }

    #[test]
    fn custom_agent_without_resume_command_has_no_native_resume() {
        let mut custom = bare_entry("custom", "custom", "custom");
        assert_eq!(custom.effective_resume_command(), None);
        custom.extra_commands = vec!["my-custom".into()];
        assert_eq!(custom.effective_resume_command(), None);
    }

    #[test]
    fn antigravity_resume_command_tracks_safe_overrides_and_rejects_metacharacters() {
        let home = tempfile::tempdir().unwrap();
        let mut ov = crate::agents::overrides::AgentOverrides::default();
        crate::agents::overrides::set_commands(&mut ov, ANTIGRAVITY_CLI_ID, vec!["my-agy".into()])
            .unwrap();
        crate::agents::overrides::save_overrides(home.path(), &ov).unwrap();
        let catalog = load_catalog_with(None, Some(home.path()));
        assert_eq!(
            catalog.antigravity_resume_command().as_deref(),
            Some("my-agy -c")
        );

        for unsafe_cmd in [
            "agy;id",
            "agy && rm",
            "$(whoami)",
            "agy`id`",
            "agy|cat",
            "sh -c whoami",
            "my-agy --evil",
            "-c",
        ] {
            let mut bad = load_catalog_from(None);
            let agy = bad
                .agents
                .iter_mut()
                .find(|entry| entry.id == ANTIGRAVITY_CLI_ID)
                .unwrap();
            agy.extra_commands = vec![unsafe_cmd.into()];
            assert_eq!(
                bad.antigravity_resume_command(),
                None,
                "unsafe override {unsafe_cmd:?} must be rejected"
            );
        }

        let mut bad_args = load_catalog_from(None);
        let agy = bad_args
            .agents
            .iter_mut()
            .find(|entry| entry.id == ANTIGRAVITY_CLI_ID)
            .unwrap();
        agy.launch.resume_command = Some("agy -c; touch /tmp/evil".into());
        assert_eq!(bad_args.antigravity_resume_command(), None);
    }

    #[test]
    fn load_catalog_with_injects_overrides_and_ignores_unknown_ids() {
        let home = tempfile::tempdir().unwrap();
        let mut ov = crate::agents::overrides::AgentOverrides::default();
        crate::agents::overrides::set_commands(&mut ov, "claude-code", vec!["myclaude".into()])
            .unwrap();
        crate::agents::overrides::set_commands(&mut ov, "ghost-agent", vec!["ghost".into()])
            .unwrap();
        crate::agents::overrides::save_overrides(home.path(), &ov).unwrap();
        let catalog = load_catalog_with(None, Some(home.path()));
        let claude = catalog
            .agents
            .iter()
            .find(|a| a.id == "claude-code")
            .unwrap();
        assert_eq!(claude.extra_commands, vec!["myclaude".to_string()]);
        assert_eq!(claude.effective_commands(), vec!["claude", "myclaude"]);
        // 未知 agent_id 的 override 静默忽略(不报错、不产生条目)
        assert!(!catalog.agents.iter().any(|a| a.id == "ghost-agent"));
        assert!(catalog.warnings.is_empty());
        // 无 overrides 的条目 extra_commands 为空
        let kimi = catalog.agents.iter().find(|a| a.id == "kimi-code").unwrap();
        assert!(kimi.extra_commands.is_empty());
        // 2026-09-27:kimi-code 的 proctitle 别名进 builtin 并集
        assert_eq!(kimi.effective_commands(), vec!["kimi", "kimi-code"]);
    }

    #[test]
    fn agents_d_override_stacks_with_command_overrides() {
        // spec §2 解析顺序:agents.d 整条目覆盖 > overrides 命令名 > builtin。
        // agents.d 替换 detect.command 本身,overrides 再叠加进并集。
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("custom.toml"),
            r#"
[[agents]]
id = "claude-code"
display_name = "Claude Code (custom)"
[agents.detect]
command = "claude-ng"
[agents.launch]
command = "claude-ng"
"#,
        )
        .unwrap();
        let home = tempfile::tempdir().unwrap();
        let mut ov = crate::agents::overrides::AgentOverrides::default();
        crate::agents::overrides::set_commands(&mut ov, "claude-code", vec!["myclaude".into()])
            .unwrap();
        crate::agents::overrides::save_overrides(home.path(), &ov).unwrap();
        let catalog = load_catalog_with(Some(dir.path()), Some(home.path()));
        let claude = catalog
            .agents
            .iter()
            .find(|a| a.id == "claude-code")
            .unwrap();
        assert_eq!(
            claude.detect.command, "claude-ng",
            "agents.d 赢 detect.command"
        );
        assert_eq!(
            claude.effective_commands(),
            vec!["claude-ng", "myclaude"],
            "overrides 叠加在 agents.d 覆盖后的 detect.command 上"
        );
        assert_eq!(claude.effective_launch_command(), "myclaude");
    }

    /// 测试基线不变量:load_catalog_from(现有全部调用方)不读
    /// agent-overrides.json —— 测试行为与用户机器上的覆盖文件无关。
    #[test]
    fn load_catalog_from_does_not_read_overrides() {
        let catalog = load_catalog_from(None);
        assert!(
            catalog.agents.iter().all(|a| a.extra_commands.is_empty()),
            "load_catalog_from 不得注入 overrides"
        );
    }
}
