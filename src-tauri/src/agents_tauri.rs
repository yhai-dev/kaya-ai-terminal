//! Agent Hub：agents_list —— catalog + detect 结果一次性返回给前端。
//! 2026-08-15: agents_install —— 后台静默安装(npm 优先),事件流
//! `agents-install` 上报进度,不再开 shell tab 让用户围观。
//! agents_update —— 同一套后台任务机制跑更新(npm @latest /
//! brew upgrade / 重跑 script),事件流走 `agents-update`。

use kaya_core::agents::catalog::AgentEntry;
use kaya_core::agents::catalog::InstallKind;
use kaya_core::agents::catalog::InstallMethod;
use kaya_core::agents::catalog::{load_catalog, npm_action_package};
pub(crate) use kaya_core::agents::detect::launch_command_token as launch_token;
use kaya_core::agents::methods::ToolchainProbe;
use kaya_core::agents::{AgentActionKind, SYSTEM_CODEX_PLATFORM};
use kaya_core::llm::scrub::{scrub_text, ScrubLevel};
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::{Emitter, Manager};

mod codex_release;

#[derive(Serialize)]
pub struct InstallMethodInfo {
    pub kind: String,
    pub command: String,
    pub available: bool,
    pub recommended: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchReadiness {
    Ready,
    NotInstalled,
    NotOnRuntimePath,
    Unknown,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum CodexInstallSource {
    Managed,
    Npm,
    Homebrew,
    System,
}

fn launch_readiness(
    entry: &AgentEntry,
    installed: bool,
    command: &str,
    runtime_path: &str,
) -> LaunchReadiness {
    if !installed {
        return LaunchReadiness::NotInstalled;
    }
    let Some(token) = launch_token(command).filter(|_| !runtime_path.trim().is_empty()) else {
        return LaunchReadiness::Unknown;
    };
    if kaya_core::agents::detect::find_agent_runtime_binary(entry, token, runtime_path).is_some() {
        LaunchReadiness::Ready
    } else {
        LaunchReadiness::NotOnRuntimePath
    }
}

#[derive(Serialize)]
pub struct AgentInfo {
    pub id: String,
    pub display_name: String,
    pub homepage: Option<String>,
    pub installed: bool,
    pub version: Option<String>,
    pub install_methods: Vec<InstallMethodInfo>,
    /// 是否存在本机可用的卸载途径(npm/brew 归属校验通过;
    /// script 装的恒 false,2026-08-27)—— 面板据此显隐「卸载」按钮。
    pub can_uninstall: bool,
    /// 是否存在本机可用的更新途径(2026-10-06,review P1-4:与
    /// can_uninstall 同源于 usable_methods)—— 面板据此禁用「更新」
    /// 按钮,不再点了才报 agents_no_method:update。
    pub can_update: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    codex_update_error: Option<String>,
    /// builtin 识别名(catalog 的 detect.command;agents.d 整条目覆盖
    /// 后的值)。面板「识别名」展示的锚点(2026-09-13 改名覆盖层)。
    pub detect_command: String,
    /// 当前生效的自定义识别名(agent-overrides.json 注入,
    /// 无覆盖 → 空数组)。识别名全集 = [detect_command] ∪ aliases ∪
    /// extra_commands(与 effective_commands 同口径)。
    pub extra_commands: Vec<String>,
    /// catalog 内建的进程别名(2026-09-27,v2.4.4:kimi-code 二进制
    /// `process.title` 改写后 ps 显示 `kimi-code`,别名兜底识别;
    /// 检测专用,不影响 launch)。面板「识别名」展示用。
    pub aliases: Vec<String>,
    /// 有效启动命令:有 override 时首 token 已替换为
    /// extra_commands[0](参数保留,`codex --profile kaya` → `cx
    /// --profile kaya`),TabStrip 启动与 codex 提示都用这个值。
    pub launch_command: String,
    pub launch_readiness: LaunchReadiness,
    /// 有效原生续聊命令;未声明时前端不提供恢复入口。
    pub resume_command: Option<String>,
    /// 探测到的绝对路径(未安装 / 解析不到 → null;面板提示插值用)。
    pub bin_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    codex_install_source: Option<CodexInstallSource>,
    /// 新终端 / 新 kaya tab 的 PATH 能否解析到该命令(2026-09-12)。
    /// null = 未安装;false = 探测到了但运行时环境找不到(nvm 多版本
    /// 分叉,面板提示 + 「安装到当前环境」修复)。
    pub runtime_visible: Option<bool>,
    /// 是否可用「安装到当前环境」修复:runtime_visible==false + catalog
    /// 有 npm 包 + 运行时 PATH 上有 npm。
    pub repair_available: bool,
}

#[derive(Serialize)]
pub struct AgentsListResult {
    pub agents: Vec<AgentInfo>,
    pub warnings: Vec<String>,
}

#[tauri::command]
pub async fn agents_list() -> Result<AgentsListResult, String> {
    // review 修复(N1):同步 catalog 解析 + 逐 agent `--version` 探测可能
    // 阻塞全部 IPC(慢盘 HOME / 多 agent 时尤甚),与 audit/debug/
    // write_to_shell 已修的同类问题对齐 —— 整体搬进 spawn_blocking。
    tauri::async_runtime::spawn_blocking(move || {
        let catalog = load_catalog();
        // 2026-09-12:运行时可见性判定用「新终端 / 新 tab 实际拿到的 PATH」
        // (与 augmented_path 的搜索路径不同 —— 后者故意含全部 nvm 版本
        // bin);npm 是否存在也按运行时 PATH 查,修复按钮只在两者都成立且
        // 探测到副本不可见时才可用。
        let runtime_path = kaya_core::agents::detect::runtime_path();
        let search_path = kaya_core::agents::detect::augmented_path();
        let runtime_npm_found =
            kaya_core::agents::detect::find_on_path_in("npm", &runtime_path).is_some();
        // 2026-08-21:逐 agent `--version` 探测改为并行(detect_all_parallel)。
        // 此前串行,每个最长 2s 超时,npm 包装 CLI 实测 1~2.2s,面板首开白屏 5s+;
        // 并行后墙钟时间 ≈ 最慢一个(~2s),结果仍按 catalog 顺序返回。
        let detected = kaya_core::agents::detect::detect_all_parallel(&catalog.agents);
        let agents = catalog
            .agents
            .iter()
            .zip(detected)
            .map(|(a, status)| {
                // 2026-08-22:available/recommended 与后台引擎同一判定
                // (ToolchainProbe.usable,含 npm sibling/归属语义)—— 面板
                // 推荐项即引擎实际会选的方式,不再出现「推荐 npm、点下去
                // 却落到 brew」的口径分裂(与 chat agent_manage status 同源)。
                // 2026-09-13 改名覆盖层:probe_entry 用
                // effective_commands(builtin ∪ aliases ∪ overrides)命中的
                // 实际 bin 做 npm 归属判定;改名后仍找得到 wrapper 旁的 npm。
                let probe = ToolchainProbe::probe_entry(a);
                let blocked = codex_blocked_in(a, &runtime_path, &search_path);
                let codex_release_owned =
                    a.id == "codex" && codex_release::owns(probe.agent_bin.as_deref());
                let agy_resume_command = a
                    .is_antigravity_cli()
                    .then(|| catalog.antigravity_resume_command())
                    .flatten();
                let launch_command = a.effective_launch_command();
                let effective_readiness =
                    launch_readiness(a, status.installed, &launch_command, &runtime_path);
                let runtime_visible = if a.id == "codex" {
                    status
                        .installed
                        .then_some(effective_readiness == LaunchReadiness::Ready)
                } else if a.is_antigravity_cli() {
                    // 恢复按钮读取此位，校验续聊命令的实际首 token。
                    status.installed.then(|| {
                        agy_resume_command.as_deref().is_some_and(|command| {
                            launch_readiness(a, true, command, &runtime_path)
                                == LaunchReadiness::Ready
                        })
                    })
                } else {
                    runtime_visibility(status.installed, &a.effective_commands(), &runtime_path)
                };
                let managed_codex =
                    a.id == "codex" && kaya_core::agents::detect::managed_codex_bin_dir().is_some();
                let repair = !blocked
                    && repair_available(
                        status.installed,
                        runtime_visible,
                        npm_package(a),
                        runtime_npm_found || managed_codex,
                    )
                    && (a.id != "codex" || launch_token(&launch_command) == Some("codex"));
                let mut methods: Vec<InstallMethodInfo> = a
                    .install
                    .methods
                    .iter()
                    .filter_map(|m| {
                        let command = m.command()?;
                        Some(InstallMethodInfo {
                            kind: kind_str(m.kind).to_string(),
                            command,
                            available: probe.usable(m, AgentActionKind::Install),
                            recommended: false,
                        })
                    })
                    .collect();
                if managed_codex {
                    methods.push(InstallMethodInfo {
                        kind: codex_release::LABEL.to_owned(),
                        command: codex_release::command_label(AgentActionKind::Install),
                        available: !status.installed
                            && !methods.iter().any(|method| method.available),
                        recommended: false,
                    });
                }
                mark_recommended(&mut methods);
                let updates = probe.usable_methods(a, AgentActionKind::Update);
                let codex_update_error = if blocked {
                    methods.clear();
                    Some("codex_path_blocked".into())
                } else {
                    (a.id == "codex" && probe.codex_update_conflict()).then(codex_install_conflict)
                };
                let codex_install_source = (a.id == "codex" && status.installed).then(|| {
                    if codex_release_owned {
                        CodexInstallSource::Managed
                    } else if probe.codex_npm_prefix().is_some()
                        || updates.iter().any(|method| method.kind == InstallKind::Npm)
                    {
                        CodexInstallSource::Npm
                    } else if probe.owns_codex_cask() {
                        CodexInstallSource::Homebrew
                    } else {
                        CodexInstallSource::System
                    }
                });
                AgentInfo {
                    id: a.id.clone(),
                    display_name: a.display_name.clone(),
                    homepage: a.homepage.clone(),
                    installed: status.installed,
                    version: status.version,
                    install_methods: methods,
                    // 语义与 update 同构(spec 要求):agent 未安装时
                    // select_npm_bin 退回 PATH npm,can_uninstall 可能为
                    // true —— 面板按钮只在 installed 分支渲染不受影响,
                    // chat 侧真点卸载会由引擎 fail fast(npm 报 not
                    // installed),不做额外 installed 门控。
                    can_uninstall: !blocked
                        && (codex_release_owned
                            || !probe
                                .usable_methods(a, AgentActionKind::Uninstall)
                                .is_empty()),
                    // 与 can_uninstall 同口径(2026-10-06),但 update 的
                    // script 语义是「重跑安装器」(catalog.rs: Update =>
                    // self.command()),curl 可用时 script 装的也 true;
                    // 归属校验不过的 npm/brew 安装恒 false,面板据此禁用
                    // 「更新」按钮。
                    can_update: codex_update_error.is_none()
                        && (codex_release_owned || !updates.is_empty()),
                    codex_update_error,
                    detect_command: a.detect.command.clone(),
                    extra_commands: a.extra_commands.clone(),
                    aliases: a.detect.aliases.clone(),
                    launch_command,
                    launch_readiness: effective_readiness,
                    resume_command: if a.is_antigravity_cli() {
                        agy_resume_command
                    } else {
                        a.effective_resume_command()
                    },
                    bin_path: (!blocked)
                        .then(|| {
                            probe
                                .agent_bin
                                .clone()
                                .or_else(|| {
                                    (a.id == "codex")
                                        .then(|| kaya_core::agents::detect::find_agent_bin(a))
                                        .flatten()
                                })
                                .map(|p| p.to_string_lossy().into_owned())
                        })
                        .flatten(),
                    codex_install_source,
                    runtime_visible,
                    repair_available: repair,
                }
            })
            .collect();
        Ok(AgentsListResult {
            agents,
            warnings: catalog.warnings,
        })
    })
    .await
    .map_err(|e| format!("agents_list spawn_blocking join error: {e}"))?
}

// ─── 2026-09-13:改名 agent 命令名覆盖层(spec:
// docs/superpowers/specs/2026-09-13-renamed-agent-command-design.md)─────
//
// 用户把 agent CLI 改名/包 wrapper(`claude` → `myclaude`)后,把自定义
// 命令名登记进 agent-overrides.json,detect / 前台识别 / npm 归属
// / launch 全部走 builtin ∪ aliases(2026-09-27 进程别名)∪ overrides
// 并集,agent_id 身份不变。

/// `agent_overrides_get` 的单条 wire 形状:数组而非 map(serde
/// transparent 的落盘形状 `{ "<id>": { "commands": [...] } }` 对 TS
/// 消费不便,这里转成 `{ agent_id, commands }` 列表,字段 snake_case)。
#[derive(Serialize)]
pub struct AgentOverrideEntry {
    pub agent_id: String,
    pub commands: Vec<String>,
}

/// home 解析失败必须报错,绝不退回空 PathBuf(相对路径会把覆盖文件
/// 写到进程 CWD —— 同 model_library::store_path 的约定)。
fn overrides_home() -> Result<std::path::PathBuf, String> {
    kaya_core::pty::env::get_home_dir().ok_or_else(|| {
        // 2026-10-06 错误码化:sentinel 由前端 localizeAgentError 映射 i18n。
        "agents_no_home".to_string()
    })
}

/// 读改名覆盖表(agent-overrides.json;缺文件/坏 JSON 降级空表)。
#[tauri::command]
pub async fn agent_overrides_get() -> Result<Vec<AgentOverrideEntry>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let home = overrides_home()?;
        let ov = kaya_core::agents::overrides::load_overrides(&home);
        Ok(ov
            .entries
            .iter()
            .map(|(id, e)| AgentOverrideEntry {
                agent_id: id.clone(),
                commands: e.commands.clone(),
            })
            .collect())
    })
    .await
    .map_err(|e| format!("agent_overrides_get spawn_blocking join error: {e}"))?
}

/// 设置某 agent 的自定义识别名(整体替换;空列表 = 删除该 agent 的覆盖
/// 条目)。校验在 kaya-core `set_commands`(非空 / 裸命令名无路径分隔符 /
/// ≤128 字节 / 去重),失败信息原样回前端 toast;0o600 原子落盘。
///
/// 保存成功后无需额外动作 —— 下次 agents_list / detect / launch 自然生效
/// (load_catalog 每次现读覆盖文件)。
///
/// 顶层参数走 tauri-macros 默认 camelCase 映射(与 agents_model_bind
/// 同款):JS 传 `{ agentId, commands }`。
#[tauri::command]
pub async fn agent_overrides_set(agent_id: String, commands: Vec<String>) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let home = overrides_home()?;
        let mut ov = kaya_core::agents::overrides::load_overrides(&home);
        kaya_core::agents::overrides::set_commands(&mut ov, &agent_id, commands)?;
        kaya_core::agents::overrides::save_overrides(&home, &ov)
            .map_err(|e| format!("save agent overrides failed: {e}"))
    })
    .await
    .map_err(|e| format!("agent_overrides_set spawn_blocking join error: {e}"))?
}

/// InstallKind → wire 短名(InstallMethodInfo.kind 字符串,前端依赖)。
fn kind_str(kind: InstallKind) -> &'static str {
    match kind {
        InstallKind::Npm => "npm",
        InstallKind::Brew => "brew",
        InstallKind::Script => "script",
    }
}

/// 推荐方式 = 可用方式里优先级最高(npm > brew > script)的一项;
/// 全不可用时保持全 false。
fn mark_recommended(methods: &mut [InstallMethodInfo]) {
    if let Some(i) = pick_preferred_method(methods) {
        methods[i].recommended = true;
    }
}

/// 安装方式优先级：npm > brew > script。
/// 国内网络下 curl | script 常被墙/慢，npm registry 可配镜像更稳；
/// brew 在 macOS 常见且无需 root。返回 available 里优先级最高一项的下标。
fn pick_preferred_method(methods: &[InstallMethodInfo]) -> Option<usize> {
    methods
        .iter()
        .enumerate()
        .filter(|(_, m)| m.available)
        .min_by_key(|(_, m)| kind_rank(&m.kind))
        .map(|(i, _)| i)
}

fn kind_rank(kind: &str) -> u8 {
    // 数值单一来源在 InstallKind::rank(2026-08-22):这里只做 wire 字符串
    // 到枚举的映射,防止两份优先级表漂移。
    match kind {
        "npm" => InstallKind::Npm.rank(),
        "brew" => InstallKind::Brew.rank(),
        _ => InstallKind::Script.rank(), // script
    }
}

/// 单次方式尝试的报告(2026-09-17 方式降级链):Done 事件与 app_log 携带
/// 全部尝试记录 —— 所有方式都失败时,用户能看到「试过哪几种、各自什么
/// 原因失败」,而不是只有最后一次的 exit code。
#[derive(Clone, Serialize)]
pub struct AttemptReport {
    /// "npm" | "brew" | "script"(kind_str 短名)
    pub method: String,
    /// 渲染出的完整命令(诊断展示用)
    pub command: String,
    pub success: bool,
    pub code: Option<i32>,
    pub error: Option<String>,
    /// 该次尝试的子进程输出尾部(与 Done.output_tail 同口径有界)
    pub output_tail: Vec<String>,
}

/// `agents-install` / `agents-update` 事件 payload(前端 AgentsPanel 监听)。
#[derive(Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InstallEvent {
    /// 一行安装输出(stdout/stderr 合并,按行)
    Log {
        agent_id: String,
        operation_id: String,
        line: String,
    },
    /// 安装结束(成功或失败,恰好一次)
    Done {
        agent_id: String,
        operation_id: String,
        /// 2026-10-06(P1-3):显示名随事件携带,前端 toast/确认框不再
        /// 用裸 agent_id(「claude-code 安装完成」→「Claude Code 安装完成」);
        /// 面板没加载过列表 / chat 发起的安装也有正确名字。
        display_name: String,
        success: bool,
        code: Option<i32>,
        error: Option<String>,
        /// 最后一次尝试的子进程输出尾部(stdout/stderr 合并,有界)——
        /// 2026-08-21:失败后 UI 只剩 "exit code: 1" 无法定位,
        /// 尾部输出随 Done 留存(前端展示 + app_log 落盘)。
        output_tail: Vec<String>,
        /// W3.4(2026-08-28):装完 detect 不到时的警告 —— 内容是 npm
        /// 实际全局 prefix 路径(prefix 也没查到则为空串);None = 无
        /// 警告。前端据此 toast 警告(非错误,安装本身成功了)。
        warning: Option<String>,
        /// 终端安装成功后，Chat 对实际选中的系统 Codex 的程序校验错误码。
        #[serde(skip_serializing_if = "Option::is_none")]
        codex_chat_error: Option<&'static str>,
        /// 2026-09-17 方式降级链:全部尝试的报告(按执行顺序;成功时含
        /// 成功前失败的尝试)。注意粒度是「方式尝试」——同一方式内的
        /// npmmirror 镜像重试不单独记录(它是同一次尝试的覆写重放)。
        /// 前端失败详情与 app_log 的数据源。
        attempts: Vec<AttemptReport>,
    },
}

/// Done 事件 / app_log 里留存的输出行数上限。
const OUTPUT_TAIL_CAP: usize = 50;

/// 单行字符上限(E14):区域封锁的 HTML 错误页常是一整行无换行的巨型
/// 文本,尾部缓冲只限行数会让它原样进 Done 事件的 output_tail,前端
/// <pre> 全量渲染污染 UI。入队前按 char 截断(不按 byte,避免切坏
/// UTF-8 多字节字符),超出部分以 … 标记。
const OUTPUT_TAIL_LINE_CAP: usize = 500;

/// 截断超长行:超过 OUTPUT_TAIL_LINE_CAP 个字符时保留前 N 个 char +
/// 「…」;短行原样返回(避免无谓的字符串拷贝调用方传入即所有,此处
/// 只在确实截断时分配新串)。
fn truncate_tail_line(line: String) -> String {
    if line.chars().count() <= OUTPUT_TAIL_LINE_CAP {
        return line;
    }
    let mut s: String = line.chars().take(OUTPUT_TAIL_LINE_CAP).collect();
    s.push('…');
    s
}

/// 排空 reader 任务的最长等待(review 2026-08-21:script 方式 `curl | bash`
/// 的安装器可能 fork 孙进程继承管道写端,reader 永远等不到 EOF ——
/// 无界 await 会让 Done 发不出、AGENT_TASK_RUNNING 永久占用)。
const TAIL_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// install / update / uninstall 子进程的整体超时(review W3,2026-08-31:
/// npm 永久挂起时 `child.wait()` 无界 —— Done 事件永不发、前端卡片永远
/// installing、AGENT_TASK_RUNNING 单任务闸永久占用)。10 分钟对正常安装
/// 足够宽,对死挂足够短;超时走失败路径发 Done,guard drop 复位不受影响。
const INSTALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// 动作的 wire 动词(sentinel 字段用,与 InstallEvent 的 action 同形)。
fn action_verb(action: AgentActionKind) -> &'static str {
    match action {
        AgentActionKind::Install => "install",
        AgentActionKind::Update => "update",
        AgentActionKind::Uninstall => "uninstall",
    }
}

/// 超时失败的错误 sentinel(2026-10-06 错误码化):
/// `agents_timeout:<verb>:<minutes>` —— 措辞与「uninstall 不提镜像」的
/// 差异归前端 i18n(localizeAgentError),Rust 只携带结构化事实。
/// 不触发 W3.3 镜像重试:sentinel 不含 ECONNRESET 等网络类标记,超时
/// 只报给编排层,不做猜测式重试。
fn timeout_error(action: AgentActionKind) -> String {
    format!(
        "agents_timeout:{}:{}",
        action_verb(action),
        INSTALL_TIMEOUT.as_secs() / 60
    )
}

/// `child.wait()` 的超时结果。
enum WaitOutcome {
    /// 子进程在时限内退出(wait 本身的 io::Result 原样带回)。
    Exited(std::io::Result<std::process::ExitStatus>),
    /// 超时已 kill 并 reap。
    TimedOut,
}

/// 对 `child.wait()` 包整体超时:超时后 start_kill + reap(避免僵尸
/// 进程;kill/wait 自身的错误忽略——进程可能刚好已退出)。
///
/// 已知取舍(review R2 W3,2026-09-01):只杀直接子进程,不做
/// process group / Job Object —— npm lifecycle(postinstall 的
/// node)、script 安装器里的 curl 等孙进程会被孤儿化继续跑;Done
/// 已报失败后孙进程仍可能在写全局 prefix,用户立刻重试安装可能
/// 并发撞车。概率低(挂起 10min 且孙进程仍有实质工作的组合)、
/// blast radius 有界,跨平台进程组杀改动面大,故只如实声明。
async fn wait_child_bounded(
    child: &mut tokio::process::Child,
    timeout: std::time::Duration,
) -> WaitOutcome {
    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(res) => WaitOutcome::Exited(res),
        Err(_) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            WaitOutcome::TimedOut
        }
    }
}

/// 有界尾部缓冲:超出上限挤掉最早的行;单行超长按 char 截断(E14)。
fn push_tail(tail: &mut std::collections::VecDeque<String>, line: String) {
    if tail.len() >= OUTPUT_TAIL_CAP {
        tail.pop_front();
    }
    tail.push_back(truncate_tail_line(line));
}

/// 有界等待所有 reader 到 EOF(或超时),返回尾部快照。
/// 超时取当前已有行 —— 诊断用部分尾部完全够,卡住任务不可接受。
async fn collect_tail(
    readers: Vec<tokio::task::JoinHandle<()>>,
    tail: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<String>>>,
    timeout: std::time::Duration,
) -> Vec<String> {
    for r in readers {
        let _ = tokio::time::timeout(timeout, r).await;
    }
    // v2.1.10 review R2:与 pty_tauri 惯例对齐,poison 后取内层值继续,
    // 不 panic(reader panic 不该连带炸掉安装任务的 Done 收尾)。
    tail.lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .cloned()
        .collect()
}

/// 同一时间只允许一个安装/更新任务。AtomicBool 而不是 Mutex —— 这里
/// 保护的是"是否已有任务在跑"这一个布尔语义,无需持有锁等任务结束。
static AGENT_TASK_RUNNING: AtomicBool = AtomicBool::new(false);

/// 任务结束(含 panic)时复位 AGENT_TASK_RUNNING 的 drop guard ——
/// 后台任务里的复位必须是结构化的,不能靠顺序执行的 store(false)。
struct AgentTaskGuard(&'static AtomicBool);
impl Drop for AgentTaskGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn spawn_agent_task<F, Fut>(running: &'static AtomicBool, work: F) -> Result<(), String>
where
    F: FnOnce(AgentTaskGuard) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    if running.swap(true, Ordering::SeqCst) {
        return Err("agents_task_busy".into());
    }
    let guard = AgentTaskGuard(running);
    tauri::async_runtime::spawn(async move { work(guard).await });
    Ok(())
}

#[derive(Serialize)]
pub struct InstallStarted {
    pub agent_id: String,
    pub operation_id: String,
    /// 实际选中的安装方式:"npm" | "brew" | "script"
    pub method: String,
    /// 渲染出的完整命令(供 UI / app_log 展示)
    pub command: String,
}

/// 无可用方式时的错误 sentinel(2026-10-06 错误码化):
/// `agents_no_method:<verb>` —— 各动作的引导措辞(含 update/uninstall
/// 的 npm/brew 归属前提)归前端 i18n,此处不再维护英文长文案。
fn no_method_error(action: AgentActionKind) -> String {
    format!("agents_no_method:{}", action_verb(action))
}

/// 单次方式尝试的计划(prepare 阶段产物,run_action 按序消费)。
struct AttemptPlan {
    kind: InstallKind,
    /// 渲染出的完整命令(InstallStarted / 降级提示 / AttemptReport 展示用)
    command: String,
    /// npm/brew 的直接 exec argv;script 恒 None(走 sh -c command)
    argv: Option<Vec<String>>,
    codex_release: bool,
}

impl AttemptPlan {
    fn method(&self) -> &'static str {
        if self.codex_release {
            codex_release::LABEL
        } else {
            kind_str(self.kind)
        }
    }
}

/// prepare_action / prepare_repair 的返回契约。
struct PreparedAction {
    started: InstallStarted,
    /// 按优先级降序的全部可执行方式(2026-09-17 降级链,至少一种 ——
    /// 空向量由 prepare_action 转成 no_method_error)。
    attempts: Vec<AttemptPlan>,
    /// 注入安装子进程的搜索 PATH(prepare 在 spawn_blocking 里算好)。
    search_path: String,
}

/// 由探测快照列出全部可执行方式(优先级降序:npm > brew > script)并
/// 渲染每次尝试的执行参数(2026-09-17 降级链:不再是「取首项定死」,
/// 首选失败后 run_action 逐项降级,全部失败才报错)。
/// 纯函数(probe 注入),单测锁定降级链顺序。
fn plan_attempts(
    probe: &ToolchainProbe,
    entry: &AgentEntry,
    action: AgentActionKind,
) -> Vec<AttemptPlan> {
    probe
        .usable_methods(entry, action)
        .into_iter()
        .filter_map(|m| {
            let argv = action_argv(probe, m, action);
            if m.kind != InstallKind::Script && argv.is_none() {
                return None;
            }
            let command = if cfg!(unix) && entry.id == "codex" && action != AgentActionKind::Install
            {
                argv.as_deref().map(posix_command)
            } else {
                m.command_for(action)
            };
            Some(AttemptPlan {
                kind: m.kind,
                command: command.unwrap_or_default(),
                argv,
                codex_release: false,
            })
        })
        .collect()
}

fn posix_command(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| format!("'{}'", arg.replace('\'', "'\\''")))
        .collect::<Vec<_>>()
        .join(" ")
}

fn managed_codex_attempt(action: AgentActionKind) -> AttemptPlan {
    AttemptPlan {
        kind: InstallKind::Script,
        command: codex_release::command_label(action),
        argv: None,
        codex_release: true,
    }
}

/// 全部方式失败后的综合错误(纯函数,单测锁定形状)。
/// 单次尝试退化为该次的原始错误(兼容既有 UI / 测试的「exit code: N」
/// 形态);多次尝试产出 sentinel(2026-10-06 错误码化)
/// `agents_attempts_failed:<verb>:<count>:<method: reason; …>` ——
/// 「报告我们的尝试和最终失败原因」(2026-09-17)的措辞归前端 i18n,
/// 各方式原因保留原文(details 是诊断信息,面板尝试清单也单独渲染)。
fn combined_failure_error(action: AgentActionKind, reports: &[AttemptReport]) -> String {
    let verb = action_verb(action);
    if reports.len() <= 1 {
        return reports
            .first()
            .and_then(|r| r.error.clone())
            .unwrap_or_else(|| format!("{verb} failed"));
    }
    let parts: Vec<String> = reports
        .iter()
        .map(|r| {
            format!(
                "{}: {}",
                r.method,
                r.error.clone().unwrap_or_else(|| "unknown".into())
            )
        })
        .collect();
    format!(
        "agents_attempts_failed:{verb}:{}:{}",
        reports.len(),
        parts.join("; ")
    )
}

fn codex_install_conflict() -> String {
    "codex_install_conflict".to_owned()
}

/// 选择方式(npm > brew > script,只看本机真正可用的)并组装执行参数
/// (argv 构造细节见 `action_argv`)。
/// 可用性判定走 ToolchainProbe(2026-08-22 起与 agents_list 标记、chat
/// status 三方同源:update 含 npm/brew 归属校验;select_npm_bin 的
/// 「谁安装谁更新」语义也已下沉到 `kaya_core::agents::methods` 共用)。
/// 2026-09-17:返回全部可用方式的降级链(不再只取首项),run_action
/// 逐项尝试,全部失败才报综合错误。
fn prepare_action(agent_id: &str, action: AgentActionKind) -> Result<PreparedAction, String> {
    let catalog = load_catalog();
    let entry = catalog
        .agents
        .iter()
        .find(|a| a.id == agent_id)
        .ok_or_else(|| format!("agents_unknown_agent:{agent_id}"))?;
    // 2026-08-20:搜索 PATH 在这里算好(本函数在 spawn_blocking 里跑,
    // 不阻塞 async worker —— N1 原则,review M1),一路传进 run_action
    // 注入安装子进程 env。
    let runtime_path = kaya_core::agents::detect::runtime_path();
    let search_path = kaya_core::agents::detect::augmented_path();
    if codex_blocked_in(entry, &runtime_path, &search_path) {
        return Err("codex_path_blocked".into());
    }
    // 2026-09-13 改名覆盖层:probe_entry(覆盖层感知)替代
    // probe(detect.command) —— 改名用户的 install/update/uninstall 归属
    // 判定用 effective_commands 实际命中的 bin 定位 sibling npm。
    let probe = ToolchainProbe::probe_entry(entry);
    // 降级链:usable_methods 已按优先级稳定排序(npm 归属 / brew 归属
    // 等校验都在 probe 内完成);空链 = 无可用方式。
    let mut attempts = plan_attempts(&probe, entry, action);
    if agent_id == "codex" && SYSTEM_CODEX_PLATFORM {
        // 安装和修复只填补空缺，不能在等待点击或任务排队时覆盖刚出现的程序。
        if (action == AgentActionKind::Install && probe.agent_bin.is_some())
            || (action == AgentActionKind::Update && probe.codex_update_conflict())
        {
            return Err(codex_install_conflict());
        }
        let owned = codex_release::owns(probe.agent_bin.as_deref());
        if action == AgentActionKind::Install {
            attempts.retain_mut(|attempt| match attempt.kind {
                InstallKind::Npm => select_codex_npm_destination_in(
                    attempt,
                    &[&runtime_path, &search_path],
                    &search_path,
                ),
                InstallKind::Brew => {
                    select_codex_brew_destination_in(attempt, &runtime_path, &search_path)
                }
                InstallKind::Script => true,
            });
        }
        if (action != AgentActionKind::Install && owned)
            || (action == AgentActionKind::Install
                && attempts.is_empty()
                && probe.agent_bin.is_none())
        {
            if kaya_core::agents::detect::managed_codex_bin_dir().is_none() {
                return Err("codex_release_path_failed".into());
            }
            attempts = vec![managed_codex_attempt(action)];
        }
    }
    let first = attempts.first().ok_or_else(|| no_method_error(action))?;
    Ok(PreparedAction {
        started: InstallStarted {
            operation_id: uuid::Uuid::new_v4().to_string(),
            agent_id: agent_id.to_string(),
            method: first.method().to_string(),
            command: first.command.clone(),
        },
        attempts,
        search_path,
    })
}

// ─── 2026-09-12:运行时可见性 + 一键修复(nvm 多版本分叉)─────────────────
//
// 事故背景:探测用的搜索 PATH(augmented_path)故意含全部 nvm 版本 bin
// (「装没装优先于当前默认版本」),而用户终端 / 新 tab 只用登录环境 PATH。
// 两者分叉时(副本只装在非默认 nvm 版本、或默认版本那份被中断的安装
// 移走了 bin 软链),面板显示「已安装」而 `which claude` 找不到 ——
// 面板必须如实提示,并给一个把副本装进当前运行时环境的显式动作。
// 刻意**不自动**修复:会多出第二份副本,必须是用户点按钮的选择。

/// 运行时可见性(纯函数):未安装 → None;否则看运行时 PATH 能否解析
/// 任一识别名(2026-09-14 复审 round-2:必须走 effective_commands ——
/// 改名覆盖层用户只有 `myclaude` 没有 `claude`,只查 builtin 名会把
/// 「改名后正常运行」误判成「运行时不可见」,进而给出错误的修复按钮,
/// 一键修复会装进第二份 canonical 名副本,正是改名用户要避免的)。
fn runtime_visibility(installed: bool, commands: &[&str], runtime_path: &str) -> Option<bool> {
    if !installed {
        return None;
    }
    Some(
        commands
            .iter()
            .any(|c| kaya_core::agents::detect::find_on_path_in(c, runtime_path).is_some()),
    )
}

/// 已安装但运行时不可见时，可以用 npm 或 Codex 托管发行包修复。
fn repair_available(
    installed: bool,
    runtime_visible: Option<bool>,
    npm_package: Option<&str>,
    installer_available: bool,
) -> bool {
    installed && runtime_visible == Some(false) && npm_package.is_some() && installer_available
}

/// catalog 条目里 npm 方式的包名(修复只支持 npm 方式;brew/script 装的
/// 分叉只提示不修复 —— 没有「装进运行时 prefix」的同义动作)。
fn npm_package(entry: &AgentEntry) -> Option<&str> {
    entry.install.methods.iter().find_map(|m| {
        if m.kind == InstallKind::Npm {
            m.package.as_deref()
        } else {
            None
        }
    })
}

/// 修复先选择运行时 PATH 上的 npm。macOS arm64 的 Codex 再显式确定目标 prefix。
fn repair_argv(npm_bin: &std::path::Path, package: &str) -> Vec<String> {
    vec![
        npm_bin.to_string_lossy().into_owned(),
        "install".into(),
        "-g".into(),
        npm_action_package(package, AgentActionKind::Install),
    ]
}

fn visible_codex_npm_prefix(
    npm: &std::path::Path,
    configured: Option<std::path::PathBuf>,
    runtime_path: &str,
) -> Option<std::path::PathBuf> {
    // 优先保留用户已经放在 PATH 上的 npm prefix。修复隐藏 prefix 时，只可选
    // 当前 npm 本身所属、已经存在且可写的运行时目录。
    if let Some(prefix) =
        configured.filter(|prefix| prefix.is_absolute() && prefix.to_str().is_some())
    {
        if install_bin_visible(&prefix, runtime_path) && can_install_codex_in(&prefix) {
            return Some(prefix);
        }
    }
    let bin = npm
        .parent()
        .filter(|bin| bin.file_name().is_some_and(|name| name == "bin"))?;
    let prefix = bin
        .parent()
        .filter(|prefix| prefix.is_absolute() && prefix.to_str().is_some())?;
    if !std::env::split_paths(runtime_path).any(|dir| dir == bin) {
        return None;
    }
    can_install_codex_in(prefix).then(|| prefix.to_path_buf())
}

fn can_install_codex_in(prefix: &std::path::Path) -> bool {
    // npm 可把 bin 或 node_modules 指到其他目录。两个实际目标都需可写并位于 Chat 数据根之外。
    let package = prefix.join("lib/node_modules/@openai/codex");
    if !package
        .symlink_metadata()
        .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
    {
        return false;
    }
    let writable = |path: &std::path::Path| {
        kaya_core::agents::detect::outside_chat_data(path) && codex_npm_dir_writable(path)
    };
    writable(&prefix.join("bin"))
        && package
            .ancestors()
            .skip(1)
            .find(|path| path.symlink_metadata().is_ok())
            .is_some_and(writable)
}

fn install_bin_visible(prefix: &std::path::Path, runtime_path: &str) -> bool {
    let bin = prefix.join("bin");
    let canonical_bin = bin.canonicalize().ok();
    std::env::split_paths(runtime_path).any(|dir| {
        dir == bin
            || canonical_bin
                .as_ref()
                .is_some_and(|bin| dir.canonicalize().as_ref().is_ok_and(|dir| dir == bin))
    })
}

fn codex_npm_dir_writable(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.is_dir()
            && std::ffi::CString::new(path.as_os_str().as_bytes()).is_ok_and(|path| {
                // 只探测当前用户权限。安装命令仍由 npm 处理创建和写入。
                (unsafe { libc::access(path.as_ptr(), libc::W_OK | libc::X_OK) }) == 0
            })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

fn codex_blocked_in(entry: &AgentEntry, runtime_path: &str, search_path: &str) -> bool {
    entry.id == "codex"
        && matches!(
            kaya_core::agents::detect::resolve_codex_launch_binary_in(
                entry,
                runtime_path,
                search_path,
            ),
            kaya_core::agents::detect::CodexBinaryResolution::Blocked
        )
}

fn post_install_codex_ready(
    entry: &AgentEntry,
    installed: bool,
    runtime_path: &str,
    search_path: &str,
) -> bool {
    if entry.id == "codex" {
        installed
            && matches!(
                kaya_core::agents::detect::resolve_codex_launch_binary_in(
                    entry,
                    runtime_path,
                    search_path,
                ),
                kaya_core::agents::detect::CodexBinaryResolution::Found(_)
            )
    } else {
        installed
    }
}

fn select_codex_npm_destination(
    attempt: &mut AttemptPlan,
    runtime_path: &str,
    search_path: &str,
) -> bool {
    select_codex_npm_destination_in(attempt, &[runtime_path], search_path)
}

fn select_codex_npm_destination_in(
    attempt: &mut AttemptPlan,
    visible_paths: &[&str],
    search_path: &str,
) -> bool {
    let Some(npm) = attempt.argv.as_ref().and_then(|argv| argv.first()) else {
        return false;
    };
    let npm = std::path::Path::new(npm);
    let child_path = child_path_with_bin_dir(&attempt.argv, search_path);
    let configured = kaya_core::agents::detect::npm_prefix_with(
        npm,
        &child_path,
        kaya_core::agents::detect::NPM_PREFIX_TIMEOUT,
    );
    let Some(prefix) = visible_paths
        .iter()
        .find_map(|path| visible_codex_npm_prefix(npm, configured.clone(), path))
    else {
        return false;
    };
    pin_codex_npm_destination(attempt, prefix)
}

fn pin_codex_npm_destination(attempt: &mut AttemptPlan, prefix: std::path::PathBuf) -> bool {
    let Some(argv) = attempt.argv.as_mut() else {
        return false;
    };
    argv.extend(["--prefix".into(), prefix.to_string_lossy().into_owned()]);
    attempt.command = posix_command(argv);
    true
}

fn select_codex_brew_destination_in(
    attempt: &AttemptPlan,
    runtime_path: &str,
    search_path: &str,
) -> bool {
    attempt
        .argv
        .as_ref()
        .and_then(|argv| argv.first())
        .and_then(|bin| {
            kaya_core::agents::detect::brew_prefix_with(
                std::path::Path::new(bin),
                &child_path_with_bin_dir(&attempt.argv, search_path),
                kaya_core::agents::detect::NPM_PREFIX_TIMEOUT,
            )
        })
        .is_some_and(|prefix| {
            kaya_core::agents::detect::outside_chat_data(&prefix)
                && kaya_core::agents::detect::outside_chat_data(&prefix.join("bin"))
                && (install_bin_visible(&prefix, runtime_path)
                    || install_bin_visible(&prefix, search_path))
        })
}

fn repair_no_method_error() -> String {
    // 2026-10-06 错误码化:sentinel,措辞归前端 i18n(需要 npm 包 +
    // 当前环境 PATH 上有 npm 两个前提由文案表达)。
    "agents_no_repair_method".into()
}

/// 修复准备使用运行时 PATH 上的 npm。macOS arm64 Codex 在没有可用的
/// 可见 npm 目录时使用托管发行包。修复只执行选定的一种方式。
fn plan_runtime_repair(
    entry: &AgentEntry,
    runtime_path: &str,
    search_path: &str,
    managed_codex: bool,
) -> Result<AttemptPlan, String> {
    if codex_blocked_in(entry, runtime_path, search_path) {
        return Err("codex_path_blocked".into());
    }
    let pkg = npm_package(entry).ok_or_else(repair_no_method_error)?;
    if managed_codex {
        if launch_token(&entry.effective_launch_command()) != Some("codex") {
            return Err(repair_no_method_error());
        }
        if kaya_core::agents::detect::find_agent_launch_binary(entry, runtime_path).is_some() {
            return Err(codex_install_conflict());
        }
    }
    if let Some(npm) = kaya_core::agents::detect::find_on_path_in("npm", runtime_path) {
        let mut attempt = AttemptPlan {
            kind: InstallKind::Npm,
            command: format!("{} install -g {}", npm.display(), pkg),
            argv: Some(repair_argv(&npm, pkg)),
            codex_release: false,
        };
        if !managed_codex || select_codex_npm_destination(&mut attempt, runtime_path, search_path) {
            return Ok(attempt);
        }
    }
    if managed_codex {
        if kaya_core::agents::detect::managed_codex_bin_dir().is_none() && SYSTEM_CODEX_PLATFORM {
            return Err("codex_release_path_failed".into());
        }
        return Ok(managed_codex_attempt(AgentActionKind::Install));
    }
    Err(repair_no_method_error())
}

fn prepare_repair(agent_id: &str) -> Result<PreparedAction, String> {
    let catalog = load_catalog();
    let entry = catalog
        .agents
        .iter()
        .find(|a| a.id == agent_id)
        .ok_or_else(|| format!("agents_unknown_agent:{agent_id}"))?;
    let runtime_path = kaya_core::agents::detect::runtime_path();
    let search_path = kaya_core::agents::detect::augmented_path();
    let managed_codex = agent_id == "codex" && SYSTEM_CODEX_PLATFORM;
    let attempt = plan_runtime_repair(entry, &runtime_path, &search_path, managed_codex)?;
    Ok(PreparedAction {
        started: InstallStarted {
            operation_id: uuid::Uuid::new_v4().to_string(),
            agent_id: agent_id.to_string(),
            method: attempt.method().to_string(),
            command: attempt.command.clone(),
        },
        attempts: vec![attempt],
        search_path,
    })
}

/// 由探测快照 + 选中的方式构造执行 argv(纯函数,单测锁定 —— 2026-08-27
/// review:uninstall 的 argv 与 install 只差子命令,但 `@latest` 只许出现
/// 在 update;`npm uninstall -g pkg@latest` 会被 npm 拒绝,复制粘贴回归
/// 在这里代价最高)。
/// argv 直接构造(不用 sh -c),保证用探测到的绝对路径执行,
/// 不依赖子进程 PATH —— GUI app 的 PATH 与登录 shell 不同。
/// script 保持 sh -c(curl | bash 管道),argv 为 None。
fn action_argv(
    probe: &ToolchainProbe,
    method: &InstallMethod,
    action: AgentActionKind,
) -> Option<Vec<String>> {
    match method.kind {
        InstallKind::Npm => probe.npm_for(method, action).and_then(|bin| {
            let pkg = method.package.clone().unwrap_or_default();
            let bin = bin.to_string_lossy().into_owned();
            let codex = pkg == "@openai/codex";
            let sub = if action == AgentActionKind::Uninstall {
                "uninstall"
            } else {
                "install"
            };
            let mut argv = vec![
                bin,
                sub.into(),
                "-g".into(),
                npm_action_package(&pkg, action),
            ];
            if codex && !probe.windows_host && action != AgentActionKind::Install {
                let prefix = probe.codex_npm_prefix()?;
                argv.extend(["--prefix".into(), prefix.to_str()?.into()]);
            }
            Some(argv)
        }),
        InstallKind::Brew => probe.path_brew.clone().map(|bin| {
            let sub = match action {
                AgentActionKind::Install => "install",
                AgentActionKind::Update => "upgrade",
                AgentActionKind::Uninstall => "uninstall",
            };
            let mut v = vec![bin.to_string_lossy().into_owned(), sub.into()];
            if method.cask {
                v.push("--cask".into());
            }
            v.push(method.formula.clone().unwrap_or_default());
            v
        }),
        InstallKind::Script => None,
    }
}

/// kind → 事件名映射(纯函数,单测锁定;前端 AgentsPanel 与
/// agentInstallNotices toast 都监听这三个事件名)。
fn event_name_for_kind(kind: AgentActionKind) -> &'static str {
    match kind {
        AgentActionKind::Install => "agents-install",
        AgentActionKind::Update => "agents-update",
        AgentActionKind::Uninstall => "agents-uninstall",
    }
}

/// 后台安装/更新一个 agent 的公共入口(2026-08-21 起 pub:agents_install /
/// agents_update 命令与 agent_manage LLM 工具的 starter 三方共用)。子进程
/// 输出逐行 emit 到 `event_name_for_kind(kind)`;命令本身立即返回
/// InstallStarted,结束由 Done 事件通知(前端刷新 agents_list / toast)。
/// AGENT_TASK_RUNNING 单任务闸语义不变。
pub async fn start_agent_action(
    app: tauri::AppHandle,
    agent_id: String,
    action: AgentActionKind,
) -> Result<InstallStarted, String> {
    let id = agent_id.clone();
    start_agent_action_with(app, action, false, move || prepare_action(&id, action)).await
}

/// 公共管线(闸 → spawn_blocking 准备 → app_log → 后台 run_action)。
/// prepare 的差异只在「选哪个 npm / 构造什么 argv」——普通 install/update/
/// uninstall 走 prepare_action(sibling npm + 归属校验),修复走
/// prepare_repair(运行时 PATH 的 npm)。
async fn start_agent_action_with<F>(
    app: tauri::AppHandle,
    action: AgentActionKind,
    enable_observation: bool,
    prepare: F,
) -> Result<InstallStarted, String>
where
    F: FnOnce() -> Result<PreparedAction, String> + Send + 'static,
{
    let event = event_name_for_kind(action);
    let (accepted, reply) = tokio::sync::oneshot::channel();
    // 从准备到收尾都由同一后台任务持有闸。调用方只等待起跑回执，可以独立退出。
    spawn_agent_task(&AGENT_TASK_RUNNING, move |guard| async move {
        let prepare_app = app.clone();
        let prepared = tauri::async_runtime::spawn_blocking(move || {
            let prepared = prepare()?;
            if action == AgentActionKind::Install {
                crate::agent_observation_commands::begin_install_operation(
                    &prepare_app,
                    &prepared.started.agent_id,
                    &prepared.started.operation_id,
                );
            }
            let intent = (enable_observation && action == AgentActionKind::Install).then(|| {
                crate::agent_observation_commands::capture_install_intent(
                    &prepare_app,
                    &prepared.started.agent_id,
                    &prepared.started.operation_id,
                )
            });
            Ok::<_, String>((prepared, intent))
        })
        .await
        .map_err(|err| format!("agents_{action:?} spawn_blocking join error: {err}"))
        .and_then(|value| value);
        let (
            PreparedAction {
                started,
                attempts,
                search_path,
            },
            observation_intent,
        ) = match prepared {
            Ok(value) => value,
            Err(err) => {
                drop(guard);
                let _ = accepted.send(Err(err));
                return;
            }
        };
        let log_payload = serde_json::json!({
            "agent": started.agent_id,
            "action": format!("{action:?}").to_lowercase(),
            "method": started.method,
            "command": started.command,
            "plan": attempts.iter().map(AttemptPlan::method).collect::<Vec<_>>(),
        });
        let agent_id = started.agent_id.clone();
        let operation_id = started.operation_id.clone();
        let _ = kaya_core::app_log::io::append_line("agents", "info", log_payload).await;
        let _ = accepted.send(Ok(started));
        let _guard = guard;
        let installed = run_action(
            &app,
            &agent_id,
            &operation_id,
            event,
            action,
            attempts,
            search_path,
        )
        .await;
        if installed.is_ok() {
            if agent_id == "codex" {
                if let Some(codex) =
                    app.try_state::<crate::codex_runtime_tauri::CodexRuntimeState>()
                {
                    codex.on_system_codex_changed().await;
                }
            }
            if observation_intent.is_none() {
                crate::agent_observation_commands::refresh_detected_agent(
                    app.clone(),
                    agent_id.clone(),
                )
                .await;
            }
            if let Some(intent) = observation_intent {
                let target_id = intent.as_ref().ok().map(|intent| intent.target_id.clone());
                let outcome = match intent {
                    Ok(intent) => {
                        crate::agent_observation_commands::enable_after_agent_install(
                            app.clone(),
                            intent,
                        )
                        .await
                    }
                    Err(error) => Err(error),
                };
                crate::agent_observation_commands::record_install_outcome(
                    &app,
                    &agent_id,
                    operation_id,
                    target_id,
                    outcome,
                );
            }
        }
    })?;
    reply
        .await
        .map_err(|_| "agents_task_start_failed".to_string())?
}

/// 后台安装一个 agent。选择顺序 npm > brew > script(只从机器上
/// 可用的方式里选,可用性与 agents_list 探测同源 —— 同一个 PATH)。
#[tauri::command]
pub async fn agents_install(
    app: tauri::AppHandle,
    agent_id: String,
    enable_observation: Option<bool>,
) -> Result<InstallStarted, String> {
    let id = agent_id.clone();
    start_agent_action_with(
        app,
        AgentActionKind::Install,
        enable_observation.unwrap_or(false),
        move || prepare_action(&id, AgentActionKind::Install),
    )
    .await
}

/// 把 agent 安装到**当前运行时环境**(新终端 / 新 tab 的 PATH,nvm 默认
/// 版本)。与普通 agents_install 的唯一区别:刻意使用运行时 PATH 上的 npm
/// (而不是探测到副本的 sibling npm),把副本装进用户实际使用的 prefix ——
/// 仅由面板「安装到当前环境」按钮在运行时不可见时显式触发(nvm 多版本
/// 分叉修复,2026-09-12)。事件流复用 `agents-install`。
#[tauri::command]
pub async fn agents_install_runtime(
    app: tauri::AppHandle,
    agent_id: String,
) -> Result<InstallStarted, String> {
    let id = agent_id.clone();
    start_agent_action_with(app, AgentActionKind::Install, false, move || {
        prepare_repair(&id)
    })
    .await
}

/// 后台更新一个已安装的 agent。Codex 按有效启动入口归属更新。
/// Apple Silicon 的 Codex 仅更新至 Chat 验证过的版本，其他 npm 包使用 @latest。
#[tauri::command]
pub async fn agents_update(
    app: tauri::AppHandle,
    agent_id: String,
) -> Result<InstallStarted, String> {
    start_agent_action(app, agent_id, AgentActionKind::Update).await
}

/// 后台卸载由 npm、brew 或 Kaya 官方 Codex 安装器管理的版本。
/// 入口必须通过对应安装方式的归属检查。script 安装没有卸载动作。
#[tauri::command]
pub async fn agents_uninstall(
    app: tauri::AppHandle,
    agent_id: String,
) -> Result<InstallStarted, String> {
    start_agent_action(app, agent_id, AgentActionKind::Uninstall).await
}

/// agent_manage LLM 工具的桌面端 starter(2026-08-21):把 kaya-core 的
/// AgentActionStarter 抽象接到本文件的后台安装引擎上 —— 聊天发起的
/// 安装/更新与面板按钮走完全相同的闸、事件流与 app_log。
pub struct TauriAgentActionStarter {
    pub app: tauri::AppHandle,
}

#[async_trait::async_trait]
impl kaya_core::llm::tools::agent_manage::AgentActionStarter for TauriAgentActionStarter {
    async fn start(&self, agent_id: &str, kind: AgentActionKind) -> Result<(), String> {
        start_agent_action(self.app.clone(), agent_id.to_string(), kind)
            .await
            .map(|_| ())
    }
}

/// 子进程 PATH:argv 执行时把 argv[0] 所在 bin 目录提到最前(2026-08-21,
/// npm shebang 起错 node 事故)。
///
/// 事故背景:select_npm_bin 选对了 npm(nvm v22,claude 同目录),但
/// npm-cli.js 的 shebang 是 `#!/usr/bin/env node` —— node 由子进程 PATH
/// 解析。登录快照 PATH 里 /usr/local/bin 排在 nvm 前面(nvm 初始化在
/// 交互式的 ~/.zshrc,`zsh -l -c` 快照拿不到前置顺序),于是起的是
/// /usr/local/bin/node v20.9.0:EBADENGINE 告警只是表象,真正致命的是
/// npm 按 process.execPath 推导全局 prefix → /usr/local,往 root 所有的
/// /usr/local/lib/node_modules 里 mkdir → EACCES。
///
/// npm 与它的 node 一定在同一个 bin 目录(nvm/brew/系统皆然),把该目录
/// 前置后 `env node` 必然命中配对运行时,prefix 推导也随之正确。brew
/// 同理(brew 自己的 bin 目录本来就在 PATH 里,前置无害)。script
/// (argv=None)走 sh -c,保持原 search_path 不动。
fn child_path_with_bin_dir(argv: &Option<Vec<String>>, search_path: &str) -> String {
    // W3.2(2026-08-25):PATH 分隔符按平台;纯函数核心显式传 sep,host 可测。
    let sep = if cfg!(windows) { ';' } else { ':' };
    child_path_with_bin_dir_for(sep, argv, search_path)
}

fn child_path_with_bin_dir_for(sep: char, argv: &Option<Vec<String>>, search_path: &str) -> String {
    // W3.2 自审修正(2026-08-25):父目录提取不能用 host `Path::parent`
    // —— macOS host 上 `\` 不是分隔符,brief 原实现会把 Windows 形态路径
    // (`C:\Program Files\nodejs\npm.cmd`)判为无父目录,host 测试无法
    // 覆盖 Windows 分支。改为按 sep 对应的路径分隔符做字符串切分:Unix
    // 只认 `/`(与 host Path 语义一致,文件名里的 `\` 不误切);Windows
    // 认 `\` 与 `/`(对齐 Windows host 的 Path 语义)。
    let parent = argv
        .as_ref()
        .and_then(|a| a.first())
        .and_then(|bin| {
            let pos = if sep == ';' {
                bin.rfind(['\\', '/'])
            } else {
                bin.rfind('/')
            }?;
            Some(&bin[..pos])
        })
        .filter(|dir| !dir.is_empty());
    match parent {
        Some(dir) => format!("{dir}{sep}{search_path}"),
        None => search_path.to_string(),
    }
}

/// npm 镜像重试 argv(W3.3):追加 --registry;已有 --registry 返回 None
/// (用户显式配过源,尊重,不叠加)。
fn npm_mirror_retry_argv(argv: &[String]) -> Option<Vec<String>> {
    if argv.iter().any(|a| a.starts_with("--registry")) {
        return None;
    }
    let mut v = argv.to_vec();
    v.push(format!(
        "--registry={}",
        kaya_core::agents::methods::NPM_MIRROR_REGISTRY
    ));
    Some(v)
}

/// argv[0] 的 basename 是否含 "npm"(大小写不敏感,兼容 npm.cmd /
/// npm-cli.js)。W3.4 起从 should_retry_with_mirror 抽出共用 ——
/// 镜像重试与安装后验证都要判「这是不是 npm」。
fn is_npm_argv(argv: &Option<Vec<String>>) -> bool {
    argv.as_ref()
        .and_then(|a| a.first())
        .and_then(|prog| {
            std::path::Path::new(prog)
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase().contains("npm"))
        })
        .unwrap_or(false)
}

/// 是否该用镜像重试:npm argv(script 分支 argv 为 None)+ 网络类失败。
/// argv[0] 的 basename 必须含 "npm"(大小写不敏感,兼容 npm.cmd /
/// npm-cli.js)—— 只判 argv.is_some() 会把 brew argv 误判追加
/// --registry(final review 修复波,2026-08-25)。
fn should_retry_with_mirror(argv: &Option<Vec<String>>, failure_text: &str) -> bool {
    is_npm_argv(argv) && kaya_core::agents::methods::is_npm_network_failure(failure_text)
}

/// run_action 单次执行的产物(不重试语义,重试在编排层)。
struct RunOutcome {
    success: bool,
    code: Option<i32>,
    /// spawn/wait 级错误(无退出码时)
    error: Option<String>,
    output_tail: Vec<String>,
}

/// 跑一次安装子进程:spawn(失败即返回)→ 双管道行式转发 Log → wait
/// (INSTALL_TIMEOUT 整体超时,超时 kill 走失败路径)→ 有界排空 tail。
/// 不 emit Done(编排层恰好一次的承诺所在)。
async fn run_once(
    app: &tauri::AppHandle,
    agent_id: &str,
    operation_id: &str,
    event: &'static str,
    action: AgentActionKind,
    argv: &Option<Vec<String>>,
    shell_cmd: &Option<String>,
    search_path: &str,
) -> RunOutcome {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let mut command = match (argv, shell_cmd) {
        (Some(argv), _) => {
            let mut c = tokio::process::Command::new(&argv[0]);
            c.args(&argv[1..]);
            c
        }
        (None, Some(cmd)) => {
            // W3.2(2026-08-25):Windows 无 sh,`usable` 已在 Windows 宿主上
            // 门控 Script 方式,此分支在 Windows 不可达;若未来新增 Windows
            // script 形态需改这里(如改走 pwsh -Command)。
            let mut c = tokio::process::Command::new("sh");
            c.arg("-c").arg(cmd);
            c
        }
        _ => {
            return RunOutcome {
                success: false,
                code: None,
                error: Some("empty install command".into()),
                output_tail: Vec::new(),
            }
        }
    };
    // W1.1(2026-08-25):install 子进程(npm.cmd 等)也是控制台 exe,
    // 后台安装不再闪窗口。
    kaya_core::process::no_window_tokio(&mut command);
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // 2026-08-20:argv 用的是绝对路径(不依赖子进程 PATH 找 npm/
        // brew),但 npm/各 CLI shim 的 shebang 是 `#!/usr/bin/env node`
        // —— 子进程仍需要一个含 nvm/brew 的 PATH 才能起 node。注入
        // 与检测同源的补全 PATH(登录 shell 快照 + well-known 目录),
        // 在 prepare_action 的 spawn_blocking 里算好传入(N1 原则)。
        .env("PATH", child_path_with_bin_dir(argv, search_path))
        // home 走单点 get_home_dir(Windows 移植 Phase 1a)。
        .current_dir(kaya_core::pty::env::get_home_dir().unwrap_or_default());

    let emit_log = |line: String| {
        let _ = app.emit(
            event,
            InstallEvent::Log {
                agent_id: agent_id.to_string(),
                operation_id: operation_id.to_owned(),
                line,
            },
        );
    };

    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            let error = format!("spawn failed: {e}");
            emit_log(error.clone());
            return RunOutcome {
                success: false,
                code: None,
                error: Some(error),
                output_tail: Vec::new(),
            };
        }
    };

    // 子进程输出的有界尾部缓冲(stdout/stderr 合并),随 Done 留存。
    let tail = std::sync::Arc::new(std::sync::Mutex::new(
        std::collections::VecDeque::<String>::new(),
    ));
    // stdout/stderr 两个管道各自起 reader 任务行式转发,避免互相阻塞。
    // JoinHandle 保留:child 退出后 await 两个 reader 到 EOF,保证 Done
    // 里的 output_tail 不丢最后几行。
    let mut readers = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        let app_c = app.clone();
        let id = agent_id.to_string();
        let operation = operation_id.to_owned();
        let tail_c = tail.clone();
        readers.push(tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(raw)) = lines.next_line().await {
                // R3 安全复核(L):安装子进程输出可能携带 token / 带凭据
                // URL(npm install hook 输出不可控)——与工具输出同策略,
                // 先 Strict scrub 再进 tail 缓冲与前端事件。
                // v2.3.3 review R1:emit Log 前先截断(E14 只截了 tail
                // 缓冲,巨型无换行行仍整条过 IPC 驻留前端内存;
                // truncate_tail_line 对短行原样返回,幂等)。
                let line = truncate_tail_line(scrub_text(&raw, ScrubLevel::Strict).text);
                // v2.1.10 review R2:poison 后取内层值继续(同 pty_tauri
                // 惯例),单行转发失败不该 panic 掉整个 reader。
                push_tail(
                    &mut tail_c.lock().unwrap_or_else(|e| e.into_inner()),
                    line.clone(),
                );
                let _ = app_c.emit(
                    event,
                    InstallEvent::Log {
                        agent_id: id.clone(),
                        operation_id: operation.clone(),
                        line,
                    },
                );
            }
        }));
    }
    if let Some(stderr) = child.stderr.take() {
        let app_c = app.clone();
        let id = agent_id.to_string();
        let operation = operation_id.to_owned();
        let tail_c = tail.clone();
        readers.push(tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(raw)) = lines.next_line().await {
                // v2.3.3 review R1:同 stdout,emit 前先截断。
                let line = truncate_tail_line(scrub_text(&raw, ScrubLevel::Strict).text);
                push_tail(
                    &mut tail_c.lock().unwrap_or_else(|e| e.into_inner()),
                    line.clone(),
                );
                let _ = app_c.emit(
                    event,
                    InstallEvent::Log {
                        agent_id: id.clone(),
                        operation_id: operation.clone(),
                        line,
                    },
                );
            }
        }));
    }

    let status = match wait_child_bounded(&mut child, INSTALL_TIMEOUT).await {
        WaitOutcome::Exited(Ok(s)) => s,
        WaitOutcome::Exited(Err(e)) => {
            // wait 失败也要向编排层报告(Done 恰好一次由编排层兑现),
            // 否则前端永远停在 installing。
            let error = format!("wait failed: {e}");
            // 有界排空已流出的输出(wait 失败时进程可能还
            // 活着,不能无界等 EOF)
            let output_tail = collect_tail(readers, tail.clone(), TAIL_DRAIN_TIMEOUT).await;
            return RunOutcome {
                success: false,
                code: None,
                error: Some(error),
                output_tail,
            };
        }
        WaitOutcome::TimedOut => {
            // 整体超时(review W3,2026-08-31):子进程已被 kill,按失败
            // 路径返回——编排层照常发一次 Done,前端卡片落定失败态。
            let error = timeout_error(action);
            emit_log(error.clone());
            // kill 后管道很快 EOF;孙进程占管道则 TAIL_DRAIN_TIMEOUT 兜底。
            // 注(review R1,2026-08-31):若 npm 挂起前已打印 ECONNRESET
            // 等网络错误行,output_tail 仍可能命中 is_npm_network_failure
            // 触发镜像重试 —— 最坏 10min 超时 + 一轮镜像重试再超时
            // ≈ 20min,有界,可接受,不为它额外禁重试。
            let output_tail = collect_tail(readers, tail.clone(), TAIL_DRAIN_TIMEOUT).await;
            return RunOutcome {
                success: false,
                code: None,
                error: Some(error),
                output_tail,
            };
        }
    };
    // 有界等待 reader 排空管道(EOF 后即刻返回;孙进程占管道则超时),
    // 再取尾部快照 —— 保证 Done 里的 output_tail 不丢最后几行。
    let output_tail = collect_tail(readers, tail, TAIL_DRAIN_TIMEOUT).await;
    let success = status.success();
    let code = status.code();
    let error = (!success).then(|| {
        format!(
            "exit code: {}",
            code.map(|c| c.to_string())
                .unwrap_or_else(|| "unknown".into())
        )
    });
    RunOutcome {
        success,
        code,
        error,
        output_tail,
    }
}

/// 按降级链逐个方式跑安装/更新子进程,emit Log/Done 事件到 `event`。
/// 每个方式:argv Some 时直接 exec;None(script)时 `sh -c <command>`。
/// 某方式失败且链中还有下一方式 → Log 提示后降级重试;全部方式失败才
/// 发失败 Done,error 为综合原因(各方式逐一列出,2026-09-17)。
/// Done 恰好一次(前端 installing 状态的终结承诺);W3.3 起 npm 网络类
/// 失败在**方式内**先用 npmmirror 镜像重试一次(不占降级名额);W3.4 起
/// 安装成功后做 post-install detect 验证,装完 detect 不到时 Done 附
/// warning。
async fn run_action(
    app: &tauri::AppHandle,
    agent_id: &str,
    operation_id: &str,
    event: &'static str,
    action: AgentActionKind,
    attempts: Vec<AttemptPlan>,
    search_path: String,
) -> Result<(), String> {
    let mut reports: Vec<AttemptReport> = Vec::new();
    // 成功方式在 attempts 里的下标(post_install_verify 要取它的 argv)
    let mut winner: Option<usize> = None;

    for (idx, plan) in attempts.iter().enumerate() {
        let shell_cmd = plan.argv.is_none().then(|| plan.command.clone());
        let first = if plan.codex_release {
            let result = codex_release::run(action, |line| {
                let _ = app.emit(
                    event,
                    InstallEvent::Log {
                        agent_id: agent_id.to_string(),
                        operation_id: operation_id.to_owned(),
                        line,
                    },
                );
            })
            .await;
            RunOutcome {
                success: result.is_ok(),
                code: None,
                error: result.err(),
                output_tail: Vec::new(),
            }
        } else {
            run_once(
                app,
                agent_id,
                operation_id,
                event,
                action,
                &plan.argv,
                &shell_cmd,
                &search_path,
            )
            .await
        };

        // W3.3(2026-08-25):npm 直连失败(ECONNRESET 等网络类)→ npmmirror
        // 重试一次。失败驱动,不做地区判断;业务错误(EACCES/404)不重试。
        let failure_text = format!(
            "{}\n{}",
            first.error.clone().unwrap_or_default(),
            first.output_tail.join("\n")
        );
        let outcome = if !first.success && should_retry_with_mirror(&plan.argv, &failure_text) {
            if let Some(retry_argv) = plan.argv.as_ref().and_then(|a| npm_mirror_retry_argv(a)) {
                let _ = app.emit(
                    event,
                    InstallEvent::Log {
                        agent_id: agent_id.to_string(),
                        operation_id: operation_id.to_owned(),
                        line: format!(
                            "直连 npm registry 失败,改用镜像 {} 重试…",
                            kaya_core::agents::methods::NPM_MIRROR_REGISTRY
                        ),
                    },
                );
                run_once(
                    app,
                    agent_id,
                    operation_id,
                    event,
                    action,
                    &Some(retry_argv),
                    &None,
                    &search_path,
                )
                .await
            } else {
                first
            }
        } else {
            first
        };

        let success = outcome.success;
        let error = if success {
            None
        } else {
            Some(outcome.error.clone().unwrap_or_else(|| {
                format!(
                    "exit code: {}",
                    outcome
                        .code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "unknown".into())
                )
            }))
        };
        reports.push(AttemptReport {
            method: plan.method().to_string(),
            command: plan.command.clone(),
            success,
            code: outcome.code,
            error: error.clone(),
            output_tail: outcome.output_tail.clone(),
        });
        if success {
            winner = Some(idx);
            break;
        }

        // 2026-09-17 降级链:链中还有下一方式 → 提示后降级;这是最后一
        // 种方式 → 循环自然结束,失败 Done 由下方统一发(恰好一次)。
        if let Some(next) = attempts.get(idx + 1) {
            let _ = app.emit(
                event,
                InstallEvent::Log {
                    agent_id: agent_id.to_string(),
                    operation_id: operation_id.to_owned(),
                    line: format!(
                        "{} 方式失败({}),改用 {} 方式重试…",
                        plan.method(),
                        error.unwrap_or_default(),
                        next.method(),
                    ),
                },
            );
        }
    }

    let final_success = winner.is_some();
    // 最后一次尝试的 code / output_tail 沿原语义留在 Done 顶层字段
    // (前端失败详情区与既有消费方不变;各次尝试完整记录在 attempts)。
    let last = reports.last();
    let code = last.and_then(|r| r.code);
    let output_tail = last.map(|r| r.output_tail.clone()).unwrap_or_default();
    let error = if final_success {
        None
    } else {
        Some(combined_failure_error(action, &reports))
    };

    // W3.4(2026-08-28):安装成功后验证 detect —— npm prefix 被改到
    // 注册表 PATH 之外时,装完仍 detect 不到,此前 UI 只显示「安装
    // 完成」静默误导。装完 detect 不到 → Done 附 warning(前端 toast
    // 警告而非错误)。update/uninstall 不验证(语义不属于本次事故)。
    // 延迟预算:verify 串行加在安装退出与 Done emit 之间,最坏
    // ≈ prefix 查询 3s 超时 + detect --version 2s 超时 ≈ 5s,「安装中」
    // 状态相应延长 —— 后台任务语义下可接受(review 2026-08-28 M4)。
    // 2026-09-17:验证用**成功那次尝试**的 argv(降级到 brew/script 成功
    // 时 is_npm_argv 为 false,自然跳过 —— 本验证是 npm prefix 专属)。
    let warning = if final_success && action == AgentActionKind::Install {
        let win_argv = winner
            .and_then(|i| attempts.get(i))
            .and_then(|p| p.argv.clone());
        post_install_verify(agent_id, &win_argv, &search_path).await
    } else {
        None
    };
    let codex_chat_error = if final_success
        && agent_id == "codex"
        && action != AgentActionKind::Uninstall
        && warning.is_none()
    {
        match app.try_state::<crate::codex_runtime_tauri::CodexRuntimeState>() {
            Some(runtime) => runtime.installed_system_codex_error().await,
            None => None,
        }
    } else {
        None
    };
    // 显示名随 Done 携带(2026-10-06 P1-3):catalog 查不到时回退 agent_id。
    let display_name = load_catalog()
        .agents
        .iter()
        .find(|a| a.id == agent_id)
        .map(|a| a.display_name.clone())
        .unwrap_or_else(|| agent_id.to_string());
    let _ = app.emit(
        event,
        InstallEvent::Done {
            agent_id: agent_id.to_string(),
            operation_id: operation_id.to_string(),
            display_name,
            success: final_success,
            code,
            error: error.clone(),
            output_tail: output_tail.clone(),
            warning: warning.clone(),
            codex_chat_error,
            attempts: reports.clone(),
        },
    );
    let _ = kaya_core::app_log::io::append_line(
        "agents",
        if final_success { "info" } else { "error" },
        serde_json::json!({ "agent": agent_id, "success": final_success, "code": code, "error": error, "output_tail": output_tail, "warning": warning, "codex_chat_error": codex_chat_error, "attempts": reports }),
    )
    .await;
    if final_success {
        Ok(())
    } else {
        // 动词按动作分流(此前硬编码 "install failed",update/uninstall
        // 也这么说;调用方当前丢弃该返回值,属埋雷顺手修)。
        Err(error.unwrap_or_else(|| format!("{} failed", action_verb(action))))
    }
}

/// W3.4(2026-08-28):安装后验证。用安装时**同一个 npm** 查实际全局
/// prefix(子进程 PATH 用同一个 child_path_with_bin_dir 构造),再对该
/// agent 现场重跑一次 detect:detect 到 → None(正常 Done);detect
/// 不到 → Some(prefix 路径)(prefix 也查不到时为空串,前端给通用
/// 「不在 PATH」文案)。
/// Codex 的任一安装方式还要检查新终端实际启动入口，其余 Agent 沿用 npm 检查。
async fn post_install_verify(
    agent_id: &str,
    argv: &Option<Vec<String>>,
    search_path: &str,
) -> Option<String> {
    let npm = is_npm_argv(argv);
    if agent_id != "codex" && !npm {
        return None;
    }
    let argv = argv.clone();
    let search_path = search_path.to_string();
    let agent_id = agent_id.to_string();
    // 同步 detect(spawn 子进程)搬进 spawn_blocking(N1 原则)。
    tauri::async_runtime::spawn_blocking(move || {
        // `?` 早退 = 无法验证,按「不告警」None 处理(误报比漏报糟)。
        // 两个 `?` 分支实际不可达(review 2026-08-28 M3,注释替代重构):
        // 外层已 is_npm_argv 检查(argv 非空且首项含 npm);catalog 与
        // prepare_action 同源,agent_id 必有 entry。
        // 现场重跑 detect —— augmented_path 已含 W3.4 的动态 prefix
        // 发现;这里仍 detect 不到才告警。
        let catalog = load_catalog();
        let entry = catalog.agents.iter().find(|a| a.id == agent_id)?;
        let installed = kaya_core::agents::detect::detect_agent(entry).installed;
        let ready = post_install_codex_ready(
            entry,
            installed,
            &kaya_core::agents::detect::runtime_path(),
            &kaya_core::agents::detect::augmented_path(),
        );
        if ready {
            return None;
        }
        // 与安装子进程同一个 PATH 构造，保持 npm 与其 Node 配对。
        let prefix = if npm {
            let explicit = argv
                .as_ref()?
                .windows(2)
                .find(|pair| pair[0] == "--prefix")
                .map(|pair| std::path::PathBuf::from(&pair[1]));
            explicit.or_else(|| {
                let npm = std::path::PathBuf::from(argv.as_ref()?.first()?);
                let child_path = child_path_with_bin_dir(&argv, &search_path);
                kaya_core::agents::detect::npm_prefix_with(
                    &npm,
                    &child_path,
                    kaya_core::agents::detect::NPM_PREFIX_TIMEOUT,
                )
            })
        } else {
            None
        };
        Some(
            prefix
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
        )
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn agent_task_remains_owned_after_its_start_waiter_is_dropped() {
        use std::time::Duration;
        use tokio::sync::oneshot;

        static RUNNING: AtomicBool = AtomicBool::new(false);
        let (preparing, began) = oneshot::channel();
        let (release, finish_preparing) = oneshot::channel();
        let (accepted, caller) = oneshot::channel::<()>();
        let (finished, done) = oneshot::channel();
        spawn_agent_task(&RUNNING, |guard| async move {
            preparing.send(()).unwrap();
            finish_preparing.await.unwrap();
            assert!(accepted.send(()).is_err());
            drop(guard);
            finished.send(()).unwrap();
        })
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), began)
            .await
            .unwrap()
            .unwrap();

        drop(caller);
        let overlap = spawn_agent_task(&RUNNING, |_| async { panic!("started a second task") });
        assert_eq!(overlap, Err("agents_task_busy".to_owned()));
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), done)
            .await
            .unwrap()
            .unwrap();

        let (finished, done) = oneshot::channel();
        spawn_agent_task(&RUNNING, |guard| async move {
            drop(guard);
            finished.send(()).unwrap();
        })
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), done)
            .await
            .unwrap()
            .unwrap();
    }

    fn method(kind: &str, available: bool) -> InstallMethodInfo {
        InstallMethodInfo {
            kind: kind.to_string(),
            command: "cmd".to_string(),
            available,
            recommended: false,
        }
    }

    #[test]
    fn npm_is_preferred_over_brew_and_script() {
        let mut methods = vec![
            method("script", true),
            method("brew", true),
            method("npm", true),
        ];
        mark_recommended(&mut methods);
        assert_eq!(methods.iter().filter(|m| m.recommended).count(), 1);
        assert!(methods[2].recommended, "npm should win");
    }

    #[test]
    fn npm_unavailable_falls_back_to_brew_then_script() {
        let mut no_npm = vec![method("script", true), method("brew", true)];
        mark_recommended(&mut no_npm);
        assert!(no_npm[1].recommended);

        let mut only_script = vec![method("script", true), method("brew", false)];
        mark_recommended(&mut only_script);
        assert!(only_script[0].recommended);
    }

    #[test]
    fn all_unavailable_keeps_none_recommended() {
        let mut methods = vec![method("npm", false), method("brew", false)];
        mark_recommended(&mut methods);
        assert!(methods.iter().all(|m| !m.recommended));
    }

    #[test]
    fn mixed_does_not_mark_second_available() {
        let mut methods = vec![
            method("brew", true),
            method("npm", true),
            method("script", false),
        ];
        mark_recommended(&mut methods);
        assert!(methods[1].recommended);
        assert!(!methods[0].recommended);
        assert!(!methods[2].recommended);
    }

    // ─── 2026-08-21:child_path_with_bin_dir(npm shebang 起错 node 事故)───

    #[test]
    fn child_path_prepends_argv0_bin_dir() {
        // nvm 的 npm:shebang `#!/usr/bin/env node` 必须命中同目录的 node,
        // 否则 /usr/local/bin 抢先 → 起 v20.9.0 + prefix 推导到 /usr/local。
        // Windows CI 修复(review round-3,2026-08-26):Unix 分隔符语义
        // 显式传 ':',host 无关(Windows 形态由 child_path_with_bin_dir_windows_sep
        // 覆盖)。
        let argv = Some(vec![
            "/Users/x/.nvm/versions/node/v22.16.0/bin/npm".to_string(),
            "install".to_string(),
        ]);
        let path = child_path_with_bin_dir_for(':', &argv, "/usr/local/bin:/usr/bin");
        assert_eq!(
            path,
            "/Users/x/.nvm/versions/node/v22.16.0/bin:/usr/local/bin:/usr/bin"
        );
    }

    #[test]
    fn child_path_script_keeps_search_path() {
        // script 方式(argv None)走 sh -c,不动 search_path。
        assert_eq!(
            child_path_with_bin_dir(&None, "/a:/b"),
            "/a:/b",
            "script 方式不得改 PATH"
        );
        // argv[0] 无父目录(裸命令名)时也不动。
        let bare = Some(vec!["npm".to_string(), "install".to_string()]);
        assert_eq!(child_path_with_bin_dir(&bare, "/a:/b"), "/a:/b");
    }

    #[test]
    fn child_path_with_bin_dir_windows_sep() {
        let argv = Some(vec![
            r"C:\Program Files\nodejs\npm.cmd".to_string(),
            "install".into(),
        ]);
        let out = child_path_with_bin_dir_for(';', &argv, r"C:\Windows");
        assert_eq!(out, r"C:\Program Files\nodejs;C:\Windows");
    }

    // ─── 2026-08-16 coverage: kind_rank / prepare_action ────────────────────

    #[test]
    fn kind_rank_orders_npm_brew_script() {
        assert_eq!(kind_rank("npm"), 0);
        assert_eq!(kind_rank("brew"), 1);
        assert_eq!(kind_rank("script"), 2);
        assert_eq!(kind_rank("unknown-kind"), 2, "未知 kind 按 script 处理");
    }

    // ─── 2026-08-21:agent_manage 共用入口(kind → 事件名映射)────────────

    #[test]
    fn agent_action_kind_maps_to_event_names() {
        // 面板与聊天 toast 都监听这三个事件名,映射漂移 = 前端静默失聪。
        assert_eq!(
            event_name_for_kind(kaya_core::agents::AgentActionKind::Install),
            "agents-install"
        );
        assert_eq!(
            event_name_for_kind(kaya_core::agents::AgentActionKind::Update),
            "agents-update"
        );
        assert_eq!(
            event_name_for_kind(kaya_core::agents::AgentActionKind::Uninstall),
            "agents-uninstall"
        );
    }

    #[test]
    fn no_method_error_messages() {
        // 2026-10-06 错误码化:sentinel 形状锁定(措辞在前端 i18n)。
        assert_eq!(
            no_method_error(kaya_core::agents::AgentActionKind::Install),
            "agents_no_method:install"
        );
        assert_eq!(
            no_method_error(kaya_core::agents::AgentActionKind::Update),
            "agents_no_method:update"
        );
        assert_eq!(
            no_method_error(kaya_core::agents::AgentActionKind::Uninstall),
            "agents_no_method:uninstall"
        );
    }

    #[test]
    fn prepare_action_rejects_unknown_agent() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let err = match prepare_action("not-an-agent", AgentActionKind::Install) {
            Err(e) => e,
            Ok(_) => panic!("unknown agent must be rejected"),
        };
        assert!(err.contains("agents_unknown_agent:"), "got: {err}");
    }

    // select_npm_bin 的单测随实现一起迁到了
    // crates/kaya-core/src/agents/methods.rs(2026-08-22 三方口径收敛)。

    // ─── 2026-08-27 review:action_argv 纯函数锁定(spec 承诺的回归保护)───

    fn npm_probe() -> ToolchainProbe {
        // agent 未安装(agent_bin None):select_npm_bin 直接退回 PATH npm,
        // 不触发归属校验 —— argv 形状测试不依赖宿主盘面。
        ToolchainProbe {
            path_npm: Some(std::path::PathBuf::from("/fake/bin/npm")),
            ..Default::default()
        }
    }

    fn npm_method(pkg: &str) -> InstallMethod {
        InstallMethod {
            kind: InstallKind::Npm,
            formula: None,
            cask: false,
            package: Some(pkg.to_string()),
            url: None,
        }
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn codex_chat_uses_latest_for_explicit_npm_actions_and_accepts_newer_packages() {
        let latest = "@openai/codex@latest";
        let method = npm_method("@openai/codex");
        assert_eq!(
            action_argv(&npm_probe(), &method, AgentActionKind::Install).unwrap()[3],
            latest
        );
        assert_eq!(
            repair_argv(std::path::Path::new("/bin/npm"), "@openai/codex")[3],
            latest
        );
        for action in [AgentActionKind::Install, AgentActionKind::Update] {
            assert!(method.command_for(action).unwrap().ends_with(latest));
        }
        let dir = tempfile::tempdir().unwrap();
        let package = dir.path().join("lib/node_modules/@openai/codex");
        let shim = package.join("bin/codex.js");
        std::fs::create_dir_all(shim.parent().unwrap()).unwrap();
        std::fs::write(&shim, "").unwrap();
        let probe = ToolchainProbe {
            agent_bin: Some(shim),
            ..npm_probe()
        };
        let manifest = package.join("package.json");
        for version in ["0.177.0", "0.177.3", "0.999.9", "unknown"] {
            std::fs::write(
                &manifest,
                format!(r#"{{"name":"@openai/codex","version":"{version}"}}"#),
            )
            .unwrap();
            let argv = action_argv(&probe, &method, AgentActionKind::Update);
            if version != "unknown" {
                assert_eq!(argv.unwrap()[3], latest);
            } else {
                assert!(argv.is_none(), "不得覆盖 {version}");
            }
            assert_eq!(
                action_argv(&probe, &method, AgentActionKind::Uninstall).unwrap()[3],
                "@openai/codex"
            );
        }
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn codex_chat_upgrades_the_owning_brew_cask() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("Caskroom/codex/0.177.0/bin/codex");
        std::fs::create_dir_all(program.parent().unwrap()).unwrap();
        std::fs::write(&program, "").unwrap();
        let probe = ToolchainProbe {
            path_brew: Some(dir.path().join("bin/brew")),
            agent_bin: Some(program),
            ..Default::default()
        };
        let entry = kaya_core::agents::catalog::load_catalog_from(None)
            .agents
            .into_iter()
            .find(|entry| entry.id == "codex")
            .unwrap();
        let updates = plan_attempts(&probe, &entry, AgentActionKind::Update);
        assert_eq!(updates.len(), 1);
        assert_eq!(
            &updates[0].argv.as_ref().unwrap()[1..],
            ["upgrade", "--cask", "codex"]
        );
        let plans = plan_attempts(&probe, &entry, AgentActionKind::Uninstall);
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].argv.as_ref().unwrap()[1], "uninstall");
    }

    #[cfg(unix)]
    #[test]
    fn codex_npm_update_and_uninstall_use_the_selected_prefix_even_with_another_npm() {
        let dir = tempfile::tempdir().unwrap();
        let selected = dir.path().join("selected prefix");
        let shim = selected.join("lib/node_modules/@openai/codex/bin/codex.js");
        std::fs::create_dir_all(shim.parent().unwrap()).unwrap();
        std::fs::write(&shim, "").unwrap();
        std::fs::write(
            selected.join("lib/node_modules/@openai/codex/package.json"),
            r#"{"name":"@openai/codex","version":"0.177.0"}"#,
        )
        .unwrap();
        let probe = ToolchainProbe {
            agent_bin: Some(shim),
            ..npm_probe()
        };
        let method = npm_method("@openai/codex");
        for action in [AgentActionKind::Update, AgentActionKind::Uninstall] {
            let argv = action_argv(&probe, &method, action).unwrap();
            assert_eq!(argv[0], "/fake/bin/npm");
            assert_eq!(
                &argv[argv.len() - 2..],
                [
                    "--prefix",
                    selected.canonicalize().unwrap().to_str().unwrap()
                ]
            );
        }
    }

    #[test]
    fn uninstall_argv_never_carries_latest_tag() {
        let probe = npm_probe();
        let m = npm_method("some-agent-cli");
        let argv = action_argv(&probe, &m, AgentActionKind::Uninstall).unwrap();
        assert_eq!(
            argv,
            vec!["/fake/bin/npm", "uninstall", "-g", "some-agent-cli"]
        );
        // `npm uninstall -g pkg@latest` 会被 npm 拒绝:@latest 只许出现在
        // update 分支,复制粘贴回归必须有测试拦住。
        assert!(!argv.iter().any(|a| a.contains("@latest")));
        let update = action_argv(&probe, &m, AgentActionKind::Update).unwrap();
        assert!(update.iter().any(|a| a == "some-agent-cli@latest"));
        let install = action_argv(&probe, &m, AgentActionKind::Install).unwrap();
        assert_eq!(install.last().unwrap(), "some-agent-cli");
    }

    #[test]
    fn brew_uninstall_argv_keeps_cask_flag() {
        let probe = ToolchainProbe {
            path_brew: Some(std::path::PathBuf::from("/fake/bin/brew")),
            ..Default::default()
        };
        let m = InstallMethod {
            kind: InstallKind::Brew,
            formula: Some("some-cask".to_string()),
            cask: true,
            package: None,
            url: None,
        };
        let argv = action_argv(&probe, &m, AgentActionKind::Uninstall).unwrap();
        assert_eq!(
            argv,
            vec!["/fake/bin/brew", "uninstall", "--cask", "some-cask"]
        );
    }

    #[test]
    fn script_action_argv_is_none() {
        // script 恒走 sh -c(curl | bash),三个 action 都不构造 argv。
        let probe = ToolchainProbe::default();
        let m = InstallMethod {
            kind: InstallKind::Script,
            formula: None,
            cask: false,
            package: None,
            url: Some("https://example.com/install".to_string()),
        };
        for action in [
            AgentActionKind::Install,
            AgentActionKind::Update,
            AgentActionKind::Uninstall,
        ] {
            assert!(action_argv(&probe, &m, action).is_none());
        }
    }

    // ─── 2026-09-12:运行时可见性 + 一键修复(nvm 多版本分叉)────────────

    #[test]
    fn launch_requires_the_effective_first_token_not_any_detection_alias() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let mut catalog = kaya_core::agents::catalog::load_catalog_from(None);
        let codex = catalog
            .agents
            .iter_mut()
            .find(|agent| agent.id == "codex")
            .unwrap();
        codex.extra_commands = vec!["cx".into()];
        let dir = tempfile::tempdir().unwrap();
        let suffix = if cfg!(windows) { ".exe" } else { "" };
        let install = |name: &str| {
            let file = dir.path().join(format!("{name}{suffix}"));
            std::fs::write(&file, b"").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
        };
        let path = dir.path().to_str().unwrap();
        install("codex");
        assert_eq!(
            runtime_visibility(true, &codex.effective_commands(), path),
            Some(true)
        );
        assert_eq!(
            launch_readiness(codex, true, &codex.effective_launch_command(), path),
            LaunchReadiness::NotOnRuntimePath
        );
        install("cx");
        assert_eq!(
            launch_readiness(codex, true, &codex.effective_launch_command(), path),
            LaunchReadiness::Ready
        );
        assert_eq!(codex.effective_launch_command(), "cx --profile kaya");
    }

    #[test]
    fn runtime_visibility_is_none_when_not_installed() {
        assert_eq!(
            runtime_visibility(false, &["claude"], "/definitely/not/on/path"),
            None
        );
    }

    #[test]
    fn runtime_visibility_follows_runtime_path_resolution() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let dir = tempfile::tempdir().unwrap();
        // Windows 与 unix 的 PATH 解析语义不同:Windows 要求 PATHEXT 后缀
        // (裸 `claude` 不可 CreateProcess,find_on_path_in 只认
        // .exe/.cmd/.bat),且 PATH 分隔符是 `;`(见 detect.rs);
        // unix 侧是无后缀 + 执行位、`:` 分隔。测试 fixture 按平台构造。
        #[cfg(windows)]
        let bin = dir.path().join("claude.exe");
        #[cfg(not(windows))]
        let bin = dir.path().join("claude");
        std::fs::write(&bin, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let sep = if cfg!(windows) { ";" } else { ":" };
        let path = dir.path().to_string_lossy().into_owned();
        assert_eq!(runtime_visibility(true, &["claude"], &path), Some(true));
        assert_eq!(
            runtime_visibility(true, &["claude"], &format!("/nonexistent{sep}{path}")),
            Some(true),
            "命中路径中任意一段即可见"
        );
        assert_eq!(
            runtime_visibility(true, &["claude"], "/nonexistent/only"),
            Some(false)
        );
    }

    #[test]
    fn runtime_visibility_matches_any_recognized_name() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        // 2026-09-14 复审 round-2:改名覆盖层场景 —— builtin 名不在运行时
        // PATH、override 名在,必须判可见(任一识别名命中即可),否则面板
        // 会对「改名后正常运行」的用户误报不可见并给出修复按钮。
        let dir = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let bin = dir.path().join("myclaude.exe");
        #[cfg(not(windows))]
        let bin = dir.path().join("myclaude");
        std::fs::write(&bin, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = dir.path().to_string_lossy().into_owned();
        assert_eq!(
            runtime_visibility(true, &["claude", "myclaude"], &path),
            Some(true),
            "builtin 名不可见但 override 名可见 → 整体可见"
        );
        assert_eq!(
            runtime_visibility(true, &["claude"], &path),
            Some(false),
            "只查 builtin 名的旧行为会误判(回归锁)"
        );
    }

    #[test]
    fn repair_available_only_on_divergence_with_runtime_npm() {
        // 唯一修复窗口:已安装 + 运行时 PATH 解析不到 + catalog 有 npm 包
        // + 运行时 PATH 上有 npm。其余组合一律 false(不做多余动作)。
        assert!(repair_available(true, Some(false), Some("@a/b"), true));
        assert!(!repair_available(true, Some(true), Some("@a/b"), true));
        assert!(!repair_available(false, None, Some("@a/b"), true));
        assert!(!repair_available(true, Some(false), None, true));
        assert!(!repair_available(true, Some(false), Some("@a/b"), false));
    }

    #[test]
    fn repair_argv_installs_with_given_runtime_npm() {
        // 与 action_argv 的 sibling npm 选择刻意不同:修复必须装进**运行时
        // 环境**的 prefix(argv[0] 是运行时 PATH 上的 npm),否则副本仍然
        // 落在用户终端看不到的 nvm 版本下。
        let argv = repair_argv(
            std::path::Path::new("/nvm/v24/bin/npm"),
            "@anthropic-ai/claude-code",
        );
        assert_eq!(
            argv,
            vec![
                "/nvm/v24/bin/npm",
                "install",
                "-g",
                "@anthropic-ai/claude-code"
            ]
        );
        assert!(!argv.iter().any(|a| a.contains("@latest")));
    }

    #[cfg(unix)]
    #[test]
    fn codex_npm_install_prefers_a_visible_configured_prefix_then_the_runtime_npm_prefix() {
        use std::fs;

        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let fixture = tempfile::tempdir().unwrap();
        let runtime = fixture.path().join("runtime npm's prefix");
        let hidden = fixture.path().join("hidden prefix");
        let visible = fixture.path().join("visible prefix");
        let bin = runtime.join("bin");
        let npm = bin.join("npm");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(visible.join("bin")).unwrap();
        fs::create_dir_all(&hidden).unwrap();

        let path = std::env::join_paths([bin.clone(), visible.join("bin")]).unwrap();
        let path = path.to_str().unwrap();
        let plan_for = |configured: &std::path::Path| {
            let mut attempt = AttemptPlan {
                kind: InstallKind::Npm,
                command: String::new(),
                argv: Some(repair_argv(&npm, "@openai/codex")),
                codex_release: false,
            };
            let prefix =
                visible_codex_npm_prefix(&npm, Some(configured.to_path_buf()), path).unwrap();
            assert!(pin_codex_npm_destination(&mut attempt, prefix));
            attempt
        };

        let visible_plan = plan_for(&visible);
        assert_eq!(
            visible_plan.argv.as_ref().unwrap().last().unwrap(),
            visible.to_str().unwrap()
        );
        let hidden_plan = plan_for(&hidden);
        let argv = hidden_plan.argv.as_ref().unwrap();
        assert_eq!(argv[0], npm.to_str().unwrap());
        assert_eq!(
            &argv[argv.len() - 2..],
            ["--prefix", runtime.to_str().unwrap()]
        );
        assert_eq!(hidden_plan.command, posix_command(argv));
        assert!(hidden_plan.command.ends_with("runtime npm'\\''s prefix'"));
    }

    #[cfg(unix)]
    #[test]
    fn codex_npm_destination_rejects_a_prefix_outside_the_runtime_path() {
        use std::fs;

        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let fixture = tempfile::tempdir().unwrap();
        let hidden = fixture.path().join("hidden");
        fs::create_dir_all(hidden.join("bin")).unwrap();
        let npm = hidden.join("bin/npm");
        let visible = fixture.path().join("visible");
        fs::create_dir(&visible).unwrap();
        assert_eq!(
            visible_codex_npm_prefix(&npm, Some(hidden), visible.to_str().unwrap()),
            None
        );
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn codex_runtime_repair_preserves_existing_packages_and_rechecks_the_launcher() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let npm = bin.join("npm");
        fs::write(&npm, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&npm, fs::Permissions::from_mode(0o700)).unwrap();
        let path = bin.to_str().unwrap();
        let entry = kaya_core::agents::catalog::load_catalog_from(None)
            .agents
            .into_iter()
            .find(|entry| entry.id == "codex")
            .unwrap();
        let repair = || plan_runtime_repair(&entry, path, path, true);
        let plan = repair().unwrap();
        assert!(plan.command.contains("@openai/codex@latest"));
        fs::create_dir_all(dir.path().join("lib/node_modules/@openai/codex")).unwrap();
        assert!(repair().unwrap().codex_release);
        fs::copy(&npm, bin.join("codex")).unwrap();
        assert_eq!(repair().err(), Some(codex_install_conflict()));
    }

    #[test]
    fn codex_runtime_repair_can_use_the_official_archive_without_npm() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().to_str().unwrap();
        let mut codex = load_catalog()
            .agents
            .into_iter()
            .find(|entry| entry.id == "codex")
            .unwrap();
        let plan = plan_runtime_repair(&codex, path, path, true).unwrap();
        assert!(plan.codex_release);
        assert!(plan.argv.is_none());
        assert_eq!(
            plan_runtime_repair(&codex, path, path, false).err(),
            Some(repair_no_method_error())
        );

        codex.extra_commands = vec!["cx".into()];
        assert_eq!(
            plan_runtime_repair(&codex, path, path, true).err(),
            Some(repair_no_method_error())
        );
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn codex_runtime_repair_blocks_search_path_codex_in_chat_data() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let data_root = kaya_core::data_root::kaya_root().unwrap();
        let blocked_dir = data_root.join("bin");
        fs::create_dir_all(&blocked_dir).unwrap();
        let blocked_codex = blocked_dir.join("codex");
        fs::write(&blocked_codex, "#!/bin/sh\necho 'codex-cli 0.177.0'\n").unwrap();
        fs::set_permissions(&blocked_codex, fs::Permissions::from_mode(0o700)).unwrap();

        let safe_dir = tempfile::tempdir().unwrap();
        let safe_codex = safe_dir.path().join("codex");
        fs::write(&safe_codex, "#!/bin/sh\necho 'codex-cli 0.177.1'\n").unwrap();
        fs::set_permissions(&safe_codex, fs::Permissions::from_mode(0o700)).unwrap();

        let empty_rt_dir = tempfile::tempdir().unwrap();
        let empty_rt = empty_rt_dir.path().to_str().unwrap();
        let search_path = format!(
            "{}:{}",
            blocked_dir.to_string_lossy(),
            safe_dir.path().to_string_lossy()
        );
        let codex = kaya_core::agents::catalog::load_catalog_from(None)
            .agents
            .into_iter()
            .find(|entry| entry.id == "codex")
            .unwrap();

        assert_eq!(
            plan_runtime_repair(&codex, empty_rt, &search_path, true).err(),
            Some("codex_path_blocked".into())
        );
        assert!(codex_blocked_in(&codex, empty_rt, &search_path));
        assert!(codex_blocked_in(
            &codex,
            &blocked_dir.to_string_lossy(),
            safe_dir.path().to_str().unwrap()
        ));
        assert_eq!(
            plan_runtime_repair(
                &codex,
                &blocked_dir.to_string_lossy(),
                safe_dir.path().to_str().unwrap(),
                true
            )
            .err(),
            Some("codex_path_blocked".into())
        );

        // M1: post_install_codex_ready 对 Blocked / Missing 返回 false，对 runtime 或 search 回退命中返回 true。
        assert!(!post_install_codex_ready(
            &codex,
            true,
            empty_rt,
            &search_path
        ));
        assert!(!post_install_codex_ready(&codex, true, empty_rt, empty_rt));
        assert!(post_install_codex_ready(
            &codex,
            true,
            empty_rt,
            safe_dir.path().to_str().unwrap()
        ));
        assert!(post_install_codex_ready(
            &codex,
            true,
            safe_dir.path().to_str().unwrap(),
            empty_rt
        ));
    }

    #[cfg(unix)]
    #[test]
    fn select_codex_npm_destination_in_queries_npm_prefix_only_once() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let fixture = tempfile::tempdir().unwrap();
        let npm_prefix = fixture.path().join("npm-prefix");
        let npm_bin = npm_prefix.join("bin");
        let search_prefix = fixture.path().join("search-prefix");
        let search_bin = search_prefix.join("bin");
        let rt_dir = fixture.path().join("rt");
        fs::create_dir_all(&npm_bin).unwrap();
        fs::create_dir_all(&search_bin).unwrap();
        fs::create_dir_all(&rt_dir).unwrap();

        let count_file = fixture.path().join("npm-calls.log");
        let npm = npm_bin.join("npm");
        fs::write(
            &npm,
            format!(
                "#!/bin/sh\necho x >> \"{}\"\nprintf '%s\\n' \"{}\"\n",
                count_file.display(),
                search_prefix.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&npm, fs::Permissions::from_mode(0o700)).unwrap();

        let mut attempt = AttemptPlan {
            kind: InstallKind::Npm,
            command: String::new(),
            argv: Some(repair_argv(&npm, "@openai/codex")),
            codex_release: false,
        };
        let rt = rt_dir.to_str().unwrap();
        let sp = search_bin.to_str().unwrap();
        assert!(select_codex_npm_destination_in(&mut attempt, &[rt, sp], sp));
        assert_eq!(
            attempt
                .argv
                .as_ref()
                .unwrap()
                .windows(2)
                .find(|pair| pair[0] == "--prefix")
                .map(|pair| pair[1].as_str()),
            Some(search_prefix.to_str().unwrap())
        );
        let calls = fs::read_to_string(&count_file).unwrap();
        assert_eq!(
            calls.lines().count(),
            1,
            "npm prefix -g 只应执行一次子进程，实际调用: {calls:?}"
        );
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn agents_list_omits_fallback_bin_path_when_codex_path_blocked() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let Some(case) = std::env::var_os("KAYA_TEST_AGENTS_LIST_BLOCKED") else {
            // 覆盖两类拦截：默认命令 `codex` 与 extra_commands 覆盖名 `cx` 落入 ~/.kaya 时
            // 均不得把外部备用 `safe-bin/codex` 经 probe.agent_bin 或 find_agent_bin 回落泄露。
            for mode in ["default", "override"] {
                let home = tempfile::tempdir().unwrap();
                let blocked_dir = home.path().join(".kaya/bin");
                let safe_dir = home.path().join("safe-bin");
                fs::create_dir_all(&blocked_dir).unwrap();
                fs::create_dir_all(&safe_dir).unwrap();
                let blocked_name = if mode == "override" {
                    let mut ov = kaya_core::agents::overrides::AgentOverrides::default();
                    kaya_core::agents::overrides::set_commands(&mut ov, "codex", vec!["cx".into()])
                        .unwrap();
                    kaya_core::agents::overrides::save_overrides(home.path(), &ov).unwrap();
                    "cx"
                } else {
                    "codex"
                };
                let blocked_bin = blocked_dir.join(blocked_name);
                fs::write(&blocked_bin, "#!/bin/sh\necho 'codex-cli 0.177.0'\n").unwrap();
                fs::set_permissions(&blocked_bin, fs::Permissions::from_mode(0o700)).unwrap();
                let safe_bin = safe_dir.join("codex");
                fs::write(&safe_bin, "#!/bin/sh\necho 'codex-cli 0.177.0'\n").unwrap();
                fs::set_permissions(&safe_bin, fs::Permissions::from_mode(0o700)).unwrap();

                let test_path = format!("{}:{}", blocked_dir.display(), safe_dir.display());
                let result = std::process::Command::new(std::env::current_exe().unwrap())
                    .arg("--exact")
                    .arg(std::thread::current().name().unwrap())
                    .env("HOME", home.path())
                    .env("PATH", &test_path)
                    .env("KAYA_TEST_AGENTS_LIST_BLOCKED", mode)
                    .output()
                    .unwrap();
                assert!(
                    result.status.success(),
                    "mode={mode}\nstdout:\n{}\nstderr:\n{}",
                    String::from_utf8_lossy(&result.stdout),
                    String::from_utf8_lossy(&result.stderr)
                );
            }
            return;
        };

        let catalog = load_catalog();
        let codex_entry = catalog
            .agents
            .iter()
            .find(|a| a.id == "codex")
            .expect("catalog must contain codex");
        if case == "override" {
            assert_eq!(codex_entry.extra_commands, vec!["cx"]);
        }
        assert_eq!(
            kaya_core::agents::detect::find_agent_bin(codex_entry),
            None,
            "PATH 拦截时 find_agent_bin 必须 fail-closed 返回 None（mode={case:?}）"
        );

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let list = rt.block_on(agents_list()).unwrap();
        let codex = list
            .agents
            .into_iter()
            .find(|a| a.id == "codex")
            .expect("catalog must contain codex");
        assert!(
            !codex.installed,
            "PATH 拦截时 installed 必须为 false（mode={case:?}）"
        );
        assert_eq!(codex.version, None);
        assert!(codex.codex_install_source.is_none());
        assert_eq!(codex.runtime_visible, None);
        assert_eq!(codex.launch_readiness, LaunchReadiness::NotInstalled);
        assert!(codex.install_methods.is_empty());
        assert_eq!(
            codex.codex_update_error.as_deref(),
            Some("codex_path_blocked")
        );
        assert_eq!(
            codex.bin_path, None,
            "PATH 拦截时 agents_list 不得泄露备用 bin_path（mode={case:?}）"
        );
        assert!(!codex.can_uninstall);
        assert!(!codex.can_update);
        assert!(!codex.repair_available);
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn select_codex_brew_destination_in_rejects_chat_data_prefix_and_symlink() {
        use std::fs;
        use std::os::unix::fs::{symlink, PermissionsExt};

        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let data_root = kaya_core::data_root::kaya_root().unwrap();
        let fixture = tempfile::tempdir().unwrap();

        let make_brew = |name: &str, prefix: &std::path::Path| {
            let dir = fixture.path().join(name);
            fs::create_dir_all(&dir).unwrap();
            let brew = dir.join("brew");
            fs::write(
                &brew,
                format!("#!/bin/sh\nprintf '%s\\n' \"{}\"\n", prefix.display()),
            )
            .unwrap();
            fs::set_permissions(&brew, fs::Permissions::from_mode(0o700)).unwrap();
            AttemptPlan {
                kind: InstallKind::Brew,
                command: String::new(),
                argv: Some(vec![
                    brew.to_string_lossy().into_owned(),
                    "install".into(),
                    "--cask".into(),
                    "codex".into(),
                ]),
                codex_release: false,
            }
        };

        // 1. brew --prefix 位于受限 Chat 数据目录（~/.kaya）内：必须拒绝。
        let in_chat_prefix = data_root.join("homebrew");
        let in_chat_bin = in_chat_prefix.join("bin");
        fs::create_dir_all(&in_chat_bin).unwrap();
        let attempt_in_chat = make_brew("brew-in-chat", &in_chat_prefix);
        assert!(
            !select_codex_brew_destination_in(&attempt_in_chat, in_chat_bin.to_str().unwrap(), ""),
            "位于 ~/.kaya 内的 brew prefix 必须被拒绝"
        );

        // 2. brew --prefix 在外部，但 prefix/bin 软链指向 ~/.kaya：必须拒绝。
        let symlink_prefix = fixture.path().join("symlink-brew");
        let target_in_chat = data_root.join("brew-bin-target");
        fs::create_dir_all(&symlink_prefix).unwrap();
        fs::create_dir_all(&target_in_chat).unwrap();
        symlink(&target_in_chat, symlink_prefix.join("bin")).unwrap();
        let attempt_symlink = make_brew("brew-symlink", &symlink_prefix);
        assert!(
            !select_codex_brew_destination_in(
                &attempt_symlink,
                symlink_prefix.join("bin").to_str().unwrap(),
                ""
            ),
            "prefix/bin 软链指向 ~/.kaya 时必须被拒绝"
        );

        // 3. 合法外部 brew prefix 且可见：应放行。
        let safe_prefix = fixture.path().join("safe-brew");
        let safe_bin = safe_prefix.join("bin");
        fs::create_dir_all(&safe_bin).unwrap();
        let attempt_safe = make_brew("brew-safe", &safe_prefix);
        assert!(select_codex_brew_destination_in(
            &attempt_safe,
            safe_bin.to_str().unwrap(),
            ""
        ));
    }

    #[test]
    fn npm_package_reads_npm_method_from_catalog() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let catalog = load_catalog();
        let claude = catalog
            .agents
            .iter()
            .find(|a| a.id == "claude-code")
            .expect("builtin catalog must contain claude-code");
        assert_eq!(npm_package(claude), Some("@anthropic-ai/claude-code"));
    }

    #[test]
    fn prepare_repair_rejects_unknown_agent() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let err = match prepare_repair("not-an-agent") {
            Err(e) => e,
            Ok(_) => panic!("unknown agent must be rejected"),
        };
        assert!(err.contains("agents_unknown_agent:"), "got: {err}");
    }

    #[test]
    fn agent_info_serializes_can_uninstall_snake_case() {
        // wire 形状 tripwire:前端 AgentsPanel 按 `can_uninstall` 显隐卸载
        // 按钮,字段改名/大小写漂移 = 按钮静默消失。
        let info = AgentInfo {
            id: "x".into(),
            display_name: "X".into(),
            homepage: None,
            installed: true,
            version: None,
            install_methods: vec![],
            can_uninstall: true,
            can_update: true,
            codex_update_error: None,
            detect_command: "x".into(),
            extra_commands: vec!["myx".into()],
            aliases: vec!["x-proctitle".into()],
            launch_command: "myx".into(),
            launch_readiness: LaunchReadiness::Unknown,
            resume_command: Some("myx --continue".into()),
            bin_path: None,
            codex_install_source: Some(CodexInstallSource::Managed),
            runtime_visible: Some(false),
            repair_available: true,
        };
        let v = serde_json::to_value(&info).unwrap();
        assert_eq!(v["can_uninstall"], serde_json::json!(true));
        // 2026-10-06(P1-4):更新按钮可用性门控的 wire 契约。
        assert_eq!(v["can_update"], serde_json::json!(true));
        // 2026-09-12 运行时可见性 + 修复按钮的 wire 契约。
        assert_eq!(v["bin_path"], serde_json::json!(null));
        assert_eq!(v["codex_install_source"], "managed");
        assert_eq!(v["runtime_visible"], serde_json::json!(false));
        assert_eq!(v["repair_available"], serde_json::json!(true));
        // 2026-09-13 改名覆盖层:面板「识别名」展示与编辑器的 wire 契约。
        assert_eq!(v["detect_command"], serde_json::json!("x"));
        assert_eq!(v["extra_commands"], serde_json::json!(["myx"]));
        // 2026-09-27(v2.4.4):进程别名进 wire,面板「识别名」展示全集。
        assert_eq!(v["aliases"], serde_json::json!(["x-proctitle"]));
        assert_eq!(v["resume_command"], serde_json::json!("myx --continue"));
        assert!(
            v.get("detectCommand").is_none() && v.get("extraCommands").is_none(),
            "camelCase leak: {v}"
        );
    }

    // ─── 2026-09-13:改名覆盖层命令(agent_overrides_get/set)──────────

    #[test]
    fn agent_override_entry_serializes_snake_case() {
        // wire 形状 tripwire:agent_overrides_get 的返回值字段名是前端
        // agentOverridesGet() 的消费契约。
        let entry = AgentOverrideEntry {
            agent_id: "claude-code".into(),
            commands: vec!["myclaude".into()],
        };
        let v = serde_json::to_value(&entry).unwrap();
        assert_eq!(v["agent_id"], serde_json::json!("claude-code"));
        assert_eq!(v["commands"], serde_json::json!(["myclaude"]));
        assert!(v.get("agentId").is_none(), "camelCase leak: {v}");
    }

    // ─── 2026-08-21:失败输出尾部留存(诊断黑洞修复)─────────────────────

    #[test]
    fn push_tail_caps_buffer_at_limit() {
        let mut tail = std::collections::VecDeque::new();
        for i in 0..(OUTPUT_TAIL_CAP + 10) {
            push_tail(&mut tail, format!("line-{i}"));
        }
        assert_eq!(tail.len(), OUTPUT_TAIL_CAP);
        // 保留的是最后 N 行(最早的被挤掉)
        assert_eq!(tail.front().unwrap(), "line-10");
        assert_eq!(
            tail.back().unwrap(),
            &format!("line-{}", OUTPUT_TAIL_CAP + 9)
        );
    }

    #[test]
    fn push_tail_truncates_overlong_lines_by_chars() {
        // E14:无换行的巨型 HTML 错误页(单行)入队前必须按 char 截断,
        // 否则原样进 Done 事件的 output_tail 污染前端 <pre> 渲染。
        let mut tail = std::collections::VecDeque::new();
        // 含多字节字符(「字」3 字节/char):按 byte 切会切坏 UTF-8 或
        // 提前触发上限,这里锁定按 char 语义。
        let long = format!("{}{}", "字".repeat(300), "x".repeat(300));
        push_tail(&mut tail, long);
        let stored = tail.back().unwrap();
        assert_eq!(
            stored.chars().count(),
            OUTPUT_TAIL_LINE_CAP + 1,
            "截断后 = 上限字符 + 省略标记 …"
        );
        assert!(stored.ends_with('…'));
        assert!(
            stored.starts_with(&"字".repeat(300)),
            "前 300 个多字节字符必须完整保留(未切坏 UTF-8)"
        );

        // 短行原样入队,不受影响。
        push_tail(&mut tail, "short".to_string());
        assert_eq!(tail.back().unwrap(), "short");
    }

    // ─── 2026-08-21:collect_tail 有界排空(review:reader 永不 EOF 会
    // 让 Done 发不出 → AGENT_TASK_RUNNING 永久占用)────────────────────

    #[tokio::test]
    async fn collect_tail_returns_partial_tail_when_reader_never_ends() {
        let tail = std::sync::Arc::new(std::sync::Mutex::new(
            std::collections::VecDeque::<String>::new(),
        ));
        let t = tail.clone();
        let reader = tokio::spawn(async move {
            // 推两行后假装被孙进程拖住,永远不 EOF
            push_tail(&mut t.lock().unwrap(), "line-1".to_string());
            push_tail(&mut t.lock().unwrap(), "line-2".to_string());
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            }
        });
        let out = collect_tail(vec![reader], tail, std::time::Duration::from_millis(100)).await;
        assert_eq!(out, vec!["line-1".to_string(), "line-2".to_string()]);
    }

    #[tokio::test]
    async fn collect_tail_drains_finished_reader_fully() {
        let tail = std::sync::Arc::new(std::sync::Mutex::new(
            std::collections::VecDeque::<String>::new(),
        ));
        let t = tail.clone();
        let reader = tokio::spawn(async move {
            push_tail(&mut t.lock().unwrap(), "a".to_string());
            push_tail(&mut t.lock().unwrap(), "b".to_string());
        });
        let out = collect_tail(vec![reader], tail, std::time::Duration::from_secs(1)).await;
        assert_eq!(out, vec!["a".to_string(), "b".to_string()]);
    }

    // ─── npm 镜像重试(W3.3,2026-08-25)——

    #[test]
    fn npm_mirror_retry_argv_appends_registry() {
        let argv = vec![
            r"C:\Program Files\nodejs\npm.cmd".to_string(),
            "install".into(),
            "-g".into(),
            "@anthropic-ai/claude-code".into(),
        ];
        let retry = npm_mirror_retry_argv(&argv).unwrap();
        assert_eq!(
            retry,
            [
                r"C:\Program Files\nodejs\npm.cmd",
                "install",
                "-g",
                "@anthropic-ai/claude-code",
                "--registry=https://registry.npmmirror.com",
            ]
        );
    }

    #[test]
    fn npm_mirror_retry_argv_none_when_already_has_registry() {
        let argv = vec![
            "npm".to_string(),
            "install".into(),
            "--registry=https://example.com".into(),
        ];
        assert_eq!(npm_mirror_retry_argv(&argv), None);
    }

    #[test]
    fn should_retry_with_mirror_only_npm_network_failure() {
        // 网络类失败 + npm argv → 重试;业务失败 / 非 npm → 不重试
        let npm_argv = Some(vec!["npm".to_string(), "install".into()]);
        assert!(should_retry_with_mirror(
            &npm_argv,
            "npm error code ECONNRESET"
        ));
        assert!(!should_retry_with_mirror(
            &npm_argv,
            "npm error code EACCES"
        ));
        assert!(!should_retry_with_mirror(
            &None,
            "npm error code ECONNRESET"
        ));
        // Windows 形态:basename 含 "npm" 大小写不敏感,npm.cmd 也算 npm。
        let npm_cmd_argv = Some(vec![
            r"C:\Program Files\nodejs\npm.cmd".to_string(),
            "install".into(),
        ]);
        assert!(should_retry_with_mirror(
            &npm_cmd_argv,
            "npm error code ECONNRESET"
        ));
    }

    // ─── 2026-09-17:方式降级链(plan_attempts / combined_failure_error)───

    #[test]
    fn plan_attempts_lists_all_usable_methods_in_rank_order() {
        let catalog = kaya_core::agents::catalog::load_catalog_from(None);
        let claude = catalog
            .agents
            .iter()
            .find(|a| a.id == "claude-code")
            .unwrap();
        // npm + brew + curl 全可用 → 降级链按 rank 降序全列出
        let probe = ToolchainProbe {
            agent_bin: None,
            path_npm: Some(std::path::PathBuf::from("/fake/bin/npm")),
            path_brew: Some(std::path::PathBuf::from("/fake/bin/brew")),
            curl_available: true,
            windows_host: false,
        };
        let plans = plan_attempts(&probe, claude, AgentActionKind::Install);
        let kinds: Vec<InstallKind> = plans.iter().map(|p| p.kind).collect();
        assert_eq!(
            kinds,
            vec![InstallKind::Npm, InstallKind::Brew, InstallKind::Script]
        );
        // npm/brew 直接 exec(argv Some);script 走 sh -c(argv None)
        assert!(plans[0].argv.is_some());
        assert!(plans[1].argv.is_some());
        assert!(plans[2].argv.is_none());
        assert!(plans.iter().all(|p| !p.command.is_empty()));

        // npm 不可用 → 链自动缩短为 brew → script(可用性过滤同源)
        let probe_brew_only = ToolchainProbe {
            path_brew: Some(std::path::PathBuf::from("/fake/bin/brew")),
            curl_available: true,
            ..Default::default()
        };
        let kinds: Vec<InstallKind> =
            plan_attempts(&probe_brew_only, claude, AgentActionKind::Install)
                .iter()
                .map(|p| p.kind)
                .collect();
        assert_eq!(kinds, vec![InstallKind::Brew, InstallKind::Script]);

        // 只剩 curl(原「定死首选」行为下唯一会选中 script 的盘面)
        let probe_script_only = ToolchainProbe {
            curl_available: true,
            ..Default::default()
        };
        let plans = plan_attempts(&probe_script_only, claude, AgentActionKind::Install);
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].kind, InstallKind::Script);
    }

    #[test]
    fn plan_attempts_uninstall_excludes_script() {
        // script(curl|bash)装的没有反向操作(2026-08-27):uninstall 链
        // 只含 npm/brew,script 永不出现。
        let catalog = kaya_core::agents::catalog::load_catalog_from(None);
        let claude = catalog
            .agents
            .iter()
            .find(|a| a.id == "claude-code")
            .unwrap();
        let probe = ToolchainProbe {
            agent_bin: None,
            path_npm: Some(std::path::PathBuf::from("/fake/bin/npm")),
            path_brew: Some(std::path::PathBuf::from("/fake/bin/brew")),
            curl_available: true,
            windows_host: false,
        };
        let plans = plan_attempts(&probe, claude, AgentActionKind::Uninstall);
        assert!(plans.iter().all(|p| p.kind != InstallKind::Script));
    }

    fn attempt_report(method: &str, error: Option<&str>) -> AttemptReport {
        AttemptReport {
            method: method.to_string(),
            command: format!("{method} cmd"),
            success: error.is_none(),
            code: error.map(|_| 1),
            error: error.map(String::from),
            output_tail: vec![],
        }
    }

    #[test]
    fn combined_failure_error_single_attempt_keeps_raw_error() {
        // 单次尝试退化为原始错误(兼容既有 UI / 测试的「exit code: N」形态)。
        let reports = vec![attempt_report("script", Some("exit code: 1"))];
        assert_eq!(
            combined_failure_error(AgentActionKind::Install, &reports),
            "exit code: 1"
        );
        // 空 reports(防御:prepare 保证非空,这里只锁不 panic)
        assert_eq!(
            combined_failure_error(AgentActionKind::Install, &[]),
            "install failed"
        );
    }

    #[test]
    fn combined_failure_error_enumerates_all_attempts() {
        // 多方式全失败 → 综合错误逐一列出方式与原因(「报告我们的尝试和
        // 最终失败原因」,2026-09-17)。
        let reports = vec![
            attempt_report("npm", Some("exit code: 1")),
            attempt_report("brew", Some("exit code: 1")),
            attempt_report("script", Some("exit code: 2")),
        ];
        assert_eq!(
            combined_failure_error(AgentActionKind::Install, &reports),
            "agents_attempts_failed:install:3:npm: exit code: 1; brew: exit code: 1; script: exit code: 2"
        );
        let reports = vec![
            attempt_report("npm", Some("exit code: 1")),
            attempt_report("script", Some("exit code: 2")),
        ];
        assert_eq!(
            combined_failure_error(AgentActionKind::Update, &reports),
            "agents_attempts_failed:update:2:npm: exit code: 1; script: exit code: 2"
        );
    }

    #[test]
    fn attempt_report_serializes_snake_case() {
        // wire 形状 tripwire:前端 InstallAttempt 按 snake_case 字段消费。
        let r = attempt_report("npm", Some("exit code: 1"));
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["method"], serde_json::json!("npm"));
        assert_eq!(v["output_tail"], serde_json::json!([]));
        assert!(v.get("outputTail").is_none(), "camelCase leak: {v}");
    }

    // ─── W3.4(2026-08-28):安装后验证 + Done warning ─────────────────

    #[test]
    fn done_event_serializes_warning_snake_case() {
        // wire 形状 tripwire:前端 AgentsPanel 按 `warning` 字段 toast
        // 「prefix 不在 PATH」警告,字段改名/大小写漂移 = 警告静默丢失。
        let evt = InstallEvent::Done {
            agent_id: "claude-code".into(),
            operation_id: "install-test".into(),
            display_name: "Claude Code".into(),
            success: true,
            code: Some(0),
            error: None,
            output_tail: vec![],
            warning: Some(r"C:\Tools\npm-global".into()),
            codex_chat_error: None,
            attempts: vec![],
        };
        let v = serde_json::to_value(&evt).unwrap();
        assert_eq!(v["kind"], serde_json::json!("done"));
        assert_eq!(v["warning"], serde_json::json!(r"C:\Tools\npm-global"));
        assert!(v.get("codex_chat_error").is_none());
        // 2026-09-17 降级链:attempts 字段恒定出现(空数组也序列化)。
        assert_eq!(v["attempts"], serde_json::json!([]));
        // 2026-10-06 P1-3:display_name 恒定出现(toast 不再用裸 agent_id)。
        assert_eq!(v["display_name"], serde_json::json!("Claude Code"));
        // 无警告时字段仍出现(null)—— TS 镜像类型 `string | null`。
        let evt_none = InstallEvent::Done {
            agent_id: "x".into(),
            operation_id: "install-test".into(),
            display_name: "X".into(),
            success: true,
            code: Some(0),
            error: None,
            output_tail: vec![],
            warning: None,
            codex_chat_error: Some("sidecar_hash_mismatch"),
            attempts: vec![],
        };
        let v = serde_json::to_value(&evt_none).unwrap();
        assert!(v.get("warning").is_some_and(|w| w.is_null()));
        assert_eq!(v["codex_chat_error"], "sidecar_hash_mismatch");
    }

    #[test]
    fn is_npm_argv_matches_npm_shims_only() {
        assert!(is_npm_argv(&Some(vec!["/usr/local/bin/npm".into()])));
        assert!(is_npm_argv(&Some(vec![
            r"C:\Program Files\nodejs\npm.cmd".into()
        ])));
        assert!(!is_npm_argv(&Some(vec!["/usr/local/bin/brew".into()])));
        assert!(!is_npm_argv(&None));
        assert!(!is_npm_argv(&Some(vec![])));
    }

    #[test]
    fn should_retry_with_mirror_brew_argv_not_npm() {
        // brew argv + 网络类失败 → 不重试:只判 argv.is_some() 会给
        // brew 误追加 --registry(final review 修复波,2026-08-25)。
        let brew_argv = Some(vec![
            "/usr/local/bin/brew".to_string(),
            "install".into(),
            "x".into(),
        ]);
        assert!(!should_retry_with_mirror(
            &brew_argv,
            "npm error code ECONNRESET"
        ));
    }

    #[test]
    fn pick_preferred_method_returns_highest_rank_available() {
        let methods = vec![
            method("script", true),
            method("brew", true),
            method("npm", false),
        ];
        assert_eq!(
            pick_preferred_method(&methods),
            Some(1),
            "brew 是可用里最高优先级"
        );
        assert_eq!(
            pick_preferred_method(&[method("npm", false)]),
            None,
            "全不可用 → None"
        );
        assert_eq!(pick_preferred_method(&[]), None);
    }

    // ─── review W3(2026-08-31):安装子进程整体超时 ─────────────────

    #[test]
    fn timeout_error_message_locks_timeout_and_hint() {
        assert_eq!(INSTALL_TIMEOUT.as_secs(), 10 * 60, "整体超时 10 分钟");
        // 2026-10-06 错误码化:sentinel 形状锁定(措辞在前端 i18n;
        // 「uninstall 不提镜像」的差异由前端按 verb 分流)。
        assert_eq!(
            timeout_error(AgentActionKind::Install),
            "agents_timeout:install:10"
        );
        assert_eq!(
            timeout_error(AgentActionKind::Update),
            "agents_timeout:update:10"
        );
        assert_eq!(
            timeout_error(AgentActionKind::Uninstall),
            "agents_timeout:uninstall:10"
        );
        // sentinel 刻意不含 ECONNRESET 等网络类失败标记 —— 超时不触发
        // W3.3 镜像重试(重试由真实网络错误驱动,不做猜测式重试)。
        for m in [
            timeout_error(AgentActionKind::Install),
            timeout_error(AgentActionKind::Update),
            timeout_error(AgentActionKind::Uninstall),
        ] {
            assert!(
                !kaya_core::agents::methods::is_npm_network_failure(&m),
                "timeout sentinel 不得触发镜像重试, got: {m}"
            );
        }
    }

    /// 跨平台的长寿子进程(约 60s):unix 用 sh sleep,Windows 用 ping 计时。
    fn spawn_hanging_child() -> tokio::process::Child {
        let mut cmd = if cfg!(windows) {
            let mut c = tokio::process::Command::new("cmd");
            c.args(["/c", "ping 127.0.0.1 -n 60 >nul"]);
            c
        } else {
            let mut c = tokio::process::Command::new("sh");
            c.args(["-c", "sleep 60"]);
            c
        };
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn hanging child")
    }

    #[tokio::test(start_paused = true)]
    async fn wait_child_bounded_kills_on_timeout() {
        // start_paused 虚拟时钟:真实 60s 子进程 vs 10ms 超时,运行时
        // 空闲时时钟自动推进到 deadline,超时分支立刻触发并 kill+reap。
        let mut child = spawn_hanging_child();
        match wait_child_bounded(&mut child, std::time::Duration::from_millis(10)).await {
            WaitOutcome::TimedOut => {}
            WaitOutcome::Exited(res) => panic!("hanging child must time out, got: {res:?}"),
        }
    }

    #[tokio::test]
    async fn wait_child_bounded_returns_exit_status_before_timeout() {
        let mut cmd = if cfg!(windows) {
            let mut c = tokio::process::Command::new("cmd");
            c.args(["/c", "exit 0"]);
            c
        } else {
            let mut c = tokio::process::Command::new("sh");
            c.args(["-c", "exit 0"]);
            c
        };
        let mut child = cmd.spawn().expect("spawn quick child");
        match wait_child_bounded(&mut child, std::time::Duration::from_secs(30)).await {
            WaitOutcome::Exited(Ok(s)) => assert!(s.success()),
            WaitOutcome::Exited(Err(e)) => panic!("wait io error: {e}"),
            WaitOutcome::TimedOut => panic!("quick child must exit, not time out"),
        }
    }

    #[test]
    fn pane_labels_sync_args_deserializes_js_payload() {
        // wire tripwire:{ args: { labels: [...] } } 双包装,内层 snake_case。
        let args: PaneLabelsSyncArgs =
            serde_json::from_str(r#"{"labels":[{"tab_id":"p1","project":"文档站"}]}"#).unwrap();
        assert_eq!(args.labels.len(), 1);
        assert_eq!(args.labels[0].tab_id, "p1");
        assert_eq!(args.labels[0].project.as_deref(), Some("文档站"));
        assert_eq!(args.labels[0].instance_number, None);
        // 2026-11-16:序号(只同步序号、无项目标签的条目)同一条 wire。
        let numbered: PaneLabelsSyncArgs =
            serde_json::from_str(r#"{"labels":[{"tab_id":"p1","instance_number":4}]}"#).unwrap();
        assert_eq!(numbered.labels[0].project, None);
        assert_eq!(numbered.labels[0].instance_number, Some(4));
        // 空 payload 兜底空表
        let empty: PaneLabelsSyncArgs = serde_json::from_str("{}").unwrap();
        assert!(empty.labels.is_empty());
    }
}

// ─── 2026-09-13:agent_overrides_get/set 的真 invoke 管线测试 ─────────
//
// 与 pty_tauri::control_grant_ipc_tests 同一模式:前端 wrapper 的 vitest
// mock 锁 + Rust 函数级单测都不经过 invoke 管线,「mock 全绿、生产 wire
// 断线」是盲区。这里用 MockRuntime + get_ipc_response 走真 IPC,锁:
//   1. camelCase body(`{ agentId, commands }`,tauri-macros 默认映射,
//      与 agents_model_bind 同款)能反序列化并完成 set → get 全程;
//   2. snake_case 键(`agent_id`)必须 reject(默认 camelCase 映射的回归锁;
//      若将来显式改 rename_all = "snake_case",前端 wrapper 必须同步改);
//   3. 非法命令名(含路径分隔符)在 IPC 层被拒且不落盘。
#[cfg(test)]
mod overrides_ipc_tests {
    use super::{agent_overrides_get, agent_overrides_set};

    fn overrides_ipc_app() -> tauri::App<tauri::test::MockRuntime> {
        tauri::test::mock_builder()
            .invoke_handler(tauri::generate_handler![
                agent_overrides_get,
                agent_overrides_set,
            ])
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("build mock app")
    }

    fn ipc_request(cmd: &str, body: serde_json::Value) -> tauri::webview::InvokeRequest {
        tauri::webview::InvokeRequest {
            cmd: cmd.to_string(),
            callback: tauri::ipc::CallbackFn(0),
            error: tauri::ipc::CallbackFn(1),
            // Windows CI 修复(2026-08-25,同 pty_tauri):Windows 上协议 URL
            // 是 http://tauri.localhost,硬编码 tauri:// 会被判成 remote
            // origin → mock app 无 ACL manifest 时拒绝。
            url: if cfg!(windows) {
                "http://tauri.localhost"
            } else {
                "tauri://localhost"
            }
            .parse()
            .unwrap(),
            body: tauri::ipc::InvokeBody::Json(body),
            headers: Default::default(),
            invoke_key: tauri::test::INVOKE_KEY.to_string(),
        }
    }

    fn get_entries(
        webview: &tauri::WebviewWindow<tauri::test::MockRuntime>,
    ) -> Vec<serde_json::Value> {
        let res = tauri::test::get_ipc_response(
            webview,
            ipc_request("agent_overrides_get", serde_json::json!({})),
        )
        .expect("agent_overrides_get over IPC");
        res.deserialize::<serde_json::Value>()
            .expect("get payload is json")
            .as_array()
            .expect("get payload is array")
            .clone()
    }

    #[test]
    fn overrides_set_get_roundtrip_over_real_ipc_camel_case() {
        // HOME_LOCK + HomeGuard:写真实 ~/.kaya 前先把 HOME 切到 tempdir
        // (app_log_tauri::HomeGuard 双钉 HOME/USERPROFILE,Windows 同义)。
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let app = overrides_ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");

        // 空表起步(缺文件降级)
        assert!(get_entries(&webview).is_empty());

        // set(camelCase wire 键)→ Ok
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "agent_overrides_set",
                serde_json::json!({ "agentId": "claude-code", "commands": ["myclaude", "cl"] }),
            ),
        );
        assert!(res.is_ok(), "camelCase body 必须被接受: {res:?}");

        // get → 恰好一条,响应字段 snake_case
        let entries = get_entries(&webview);
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0]["agent_id"], "claude-code");
        assert_eq!(
            entries[0]["commands"],
            serde_json::json!(["myclaude", "cl"])
        );
        assert!(
            entries[0].get("agentId").is_none(),
            "camelCase leak: {entries:?}"
        );

        // 空列表 = 删除该 agent 的覆盖条目
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "agent_overrides_set",
                serde_json::json!({ "agentId": "claude-code", "commands": [] }),
            ),
        );
        assert!(res.is_ok(), "{res:?}");
        assert!(get_entries(&webview).is_empty(), "空列表应删条目");
    }

    #[test]
    fn overrides_set_rejects_snake_case_body_over_ipc() {
        // 回归锁:本命令刻意走 tauri-macros 默认 camelCase 映射(与
        // agents_model_bind 一致),snake_case 键必须 reject;要改成
        // snake_case 必须显式 rename_all 并同步改前端 wrapper。
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let app = overrides_ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "agent_overrides_set",
                serde_json::json!({ "agent_id": "claude-code", "commands": ["myclaude"] }),
            ),
        );
        assert!(
            res.is_err(),
            "snake_case body 必须 reject(camelCase 默认映射锁)"
        );
        assert!(get_entries(&webview).is_empty(), "reject 后不得有副作用");
    }

    #[test]
    fn overrides_set_rejects_invalid_names_over_ipc() {
        // 含路径分隔符的名字(set_commands 校验)在 IPC 层被拒且不落盘。
        let _lock = crate::HOME_LOCK.lock();
        let _home = crate::app_log_tauri::HomeGuard::new();
        let app = overrides_ipc_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("webview");
        let res = tauri::test::get_ipc_response(
            &webview,
            ipc_request(
                "agent_overrides_set",
                serde_json::json!({ "agentId": "claude-code", "commands": ["/usr/bin/claude"] }),
            ),
        );
        assert!(res.is_err(), "路径分隔符名字必须 reject: {res:?}");
        assert!(get_entries(&webview).is_empty(), "reject 后不得有副作用");
    }
}

#[derive(Debug, serde::Deserialize)]
pub struct PaneLabelEntry {
    pub tab_id: String,
    /// 项目标签(trim 后非空才有);缺省 = 无标签 / 清除。
    #[serde(default)]
    pub project: Option<String>,
    /// 本机展示序号(2026-11-16):与前端 `runningAgents` 的 `#N` 同源;
    /// 缺省 = 该 pane 无运行中本机 Agent。
    #[serde(default)]
    pub instance_number: Option<u64>,
}

#[derive(Debug, serde::Deserialize)]
pub struct PaneLabelsSyncArgs {
    #[serde(default)]
    pub labels: Vec<PaneLabelEntry>,
}

/// 大于 JS `Number.MAX_SAFE_INTEGER` 的序号不是合法展示元数据(前端与
/// 接收端同样只接受正安全整数)。
const MAX_INSTANCE_NUMBER: u64 = 9_007_199_254_740_991;

/// 非法展示序号的固定拒绝文案(不含任何用户数据;前端只按失败处理)。
const INVALID_INSTANCE_NUMBER: &str = "pane_labels_sync: invalid instance_number";

/// pane 标签 + 本机实例序号同步(2026-09-24 分层上下文 v2 spec §3.3;
/// 2026-11-16 增补序号):前端唯一写入通道,全量覆盖语义;注册表无条目的
/// tab 静默跳过(前端在 agent 出现/标签变化时重发回填)。桌面/IM/remote
/// 同一份注册表,不分双路。序号只是展示元数据,不参与路由或授权。
///
/// 非法序号(`0` / 超出安全整数)**整批拒绝**:全量覆盖语义下「条目
/// 缺席」等于「清除」,若只把非法值从投影里省略,就把既有合法序号解释成
/// 清除并可能触发 status 补推 —— 因此校验先于任何注册表写入与 peer 补推,
/// 失败时项目标签也不得被部分写入。
#[tauri::command]
pub async fn pane_labels_sync(
    registry: tauri::State<'_, kaya_core::agents::state_registry::AgentStateRegistry>,
    // 2026-10-17(跨机卡片字段对齐):标签变更定向补推对端卡片 ——
    // agent 挂着不动时改标签也能同步(relay 未运行 no-op)。
    remote: tauri::State<'_, crate::remote_tauri::RemoteState>,
    args: PaneLabelsSyncArgs,
) -> Result<(), String> {
    let mut projects: Vec<(String, String)> = Vec::new();
    let mut numbers: Vec<(String, u64)> = Vec::new();
    // 先整批校验再落盘(见上方注释):返回值出现在这一循环里时,注册表
    // 与 peer 都还没有任何副作用。
    for label in args.labels {
        if let Some(number) = label.instance_number {
            if !(1..=MAX_INSTANCE_NUMBER).contains(&number) {
                return Err(INVALID_INSTANCE_NUMBER.to_string());
            }
            numbers.push((label.tab_id.clone(), number));
        }
        if let Some(project) = label.project {
            projects.push((label.tab_id, project));
        }
    }
    // 只补推实际变化的 tab(含被清空的:全量覆盖后变 None 的条目同样
    // 在返回列表里)。前端在 runningAgents 任意变化时都会重发本命令,
    // 未变化还补推会与对端收到帧后的再同步形成 1s 周期的乒乓回环。
    let mut push_tabs =
        kaya_core::agents::state_registry::replace_pane_projects(&registry, &projects);
    push_tabs.extend(
        kaya_core::agents::state_registry::replace_pane_instance_numbers(&registry, &numbers),
    );
    // 两个字段可能命中同一 tab:合并去重后只补推一次(否则同一 tab 连发
    // 两帧,第二帧必是幂等空转)。
    push_tabs.sort();
    push_tabs.dedup();
    remote.peer_push_tab_status(&registry, &push_tabs).await;
    Ok(())
}

// ─── 2026-11-16:pane_labels_sync 非法序号的整批拒绝 ──────────────────────
// 全量覆盖语义下「条目缺席」等于「清除」。非法序号(0 / 超出 JS 安全整数)
// 若只是被从 numbers 中省略,就会把既有合法序号解释成清除,并可能连带
// 触发 status 补推 —— 因此整批必须在任何注册表写入之前拒绝(零副作用)。
#[cfg(test)]
mod pane_labels_sync_validation_tests {
    use super::{pane_labels_sync, PaneLabelEntry, PaneLabelsSyncArgs, MAX_INSTANCE_NUMBER};
    use kaya_core::agents::state_registry::{
        apply_payload, entry_snapshot, new_agent_state_registry, replace_pane_instance_numbers,
        replace_pane_projects, AgentStateRegistry,
    };
    use kaya_core::pty::status_sink::TuiInteractionPayload;
    use std::time::SystemTime;
    use tauri::Manager;

    fn payload(tab: &str) -> TuiInteractionPayload {
        TuiInteractionPayload {
            kind: "busy",
            tab_id: tab.to_string(),
            agent_id: "kimi-code".to_string(),
            excerpt: String::new(),
            options: Vec::new(),
            status: None,
        }
    }

    /// 已有合法事实:p1 = 文档站 / #4;p2 = 无标签 / 无序号。
    fn seeded_app() -> tauri::App<tauri::test::MockRuntime> {
        let app = tauri::test::mock_app();
        app.manage(new_agent_state_registry());
        app.manage(crate::remote_tauri::RemoteState::new());
        {
            let registry = app.state::<AgentStateRegistry>();
            for tab in ["p1", "p2"] {
                apply_payload(&mut registry.lock(), &payload(tab), SystemTime::now());
            }
            replace_pane_projects(&registry, &[("p1".to_string(), "文档站".to_string())]);
            replace_pane_instance_numbers(&registry, &[("p1".to_string(), 4)]);
        }
        app
    }

    fn call(
        app: &tauri::App<tauri::test::MockRuntime>,
        labels: Vec<PaneLabelEntry>,
    ) -> impl std::future::Future<Output = Result<(), String>> + '_ {
        pane_labels_sync(
            app.state::<AgentStateRegistry>(),
            app.state::<crate::remote_tauri::RemoteState>(),
            PaneLabelsSyncArgs { labels },
        )
    }

    /// 0 与超出安全整数都必须整批拒绝:同批的项目标签零写入,既有
    /// project / instance_number 逐字保持不变(不被当成「缺席 → 清除」)。
    #[tokio::test]
    async fn invalid_instance_number_rejects_whole_sync_without_side_effects() {
        let app = seeded_app();
        for invalid in [0u64, MAX_INSTANCE_NUMBER + 1] {
            let result = call(
                &app,
                vec![
                    PaneLabelEntry {
                        tab_id: "p1".to_string(),
                        project: Some("新标签".to_string()),
                        instance_number: Some(invalid),
                    },
                    PaneLabelEntry {
                        tab_id: "p2".to_string(),
                        project: Some("另一个".to_string()),
                        instance_number: None,
                    },
                ],
            )
            .await;

            // 先断言「零注册表副作用」:全量覆盖语义下,非法值若被当成
            // 缺席,既有合法事实会被静默清除 / 改写(这是被本次修复的缺陷)。
            let registry = app.state::<AgentStateRegistry>();
            let p1 = entry_snapshot(&registry, "p1").expect("p1 条目存在");
            assert_eq!(
                p1.project.as_deref(),
                Some("文档站"),
                "非法批次不得部分写入项目标签 (invalid={invalid})"
            );
            assert_eq!(
                p1.instance_number,
                Some(4),
                "既有合法序号不得被非法值清除 (invalid={invalid})"
            );
            let p2 = entry_snapshot(&registry, "p2").expect("p2 条目存在");
            assert_eq!(
                p2.project, None,
                "同批其它 tab 的标签也不得写入 (invalid={invalid})"
            );
            assert_eq!(p2.instance_number, None);

            // 且整批以固定、非敏感的错误收口(不静默成功)。
            assert_eq!(
                result.expect_err("非法序号必须整批拒绝(不得静默清除)"),
                "pane_labels_sync: invalid instance_number"
            );
        }
    }

    /// 合法批次仍照常写两个字段(防止上面的拒绝过宽)。
    #[tokio::test]
    async fn valid_sync_still_writes_project_and_instance_number() {
        let app = seeded_app();
        call(
            &app,
            vec![PaneLabelEntry {
                tab_id: "p1".to_string(),
                project: Some("新标签".to_string()),
                instance_number: Some(5),
            }],
        )
        .await
        .expect("合法批次必须成功");
        let registry = app.state::<AgentStateRegistry>();
        let p1 = entry_snapshot(&registry, "p1").expect("p1 条目存在");
        assert_eq!(p1.project.as_deref(), Some("新标签"));
        assert_eq!(p1.instance_number, Some(5));
    }
}
