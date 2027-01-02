// crates/kaya-core/src/agents/running.rs
//
//! 运行态 agent 识别:某 tab 的 PTY 前台进程是不是白名单(collaborative)
//! AI CLI。detect.rs 管「装没装」,本模块管「此刻跑没跑」。
//!
//! 机制(unix):PTY master fd(由 writer store dup 持有)`tcgetpgrp` 取前台
//! 进程组 → `ps -axo pid=,ppid=,args=` 快照 → pgid 进程及其祖先链
//! (≤8 层,agent 的内嵌 shell 工具会抢占前台)逐行匹配白名单:
//! argv0 的 basename ∈ 白名单条目的 effective_commands(detect.command
//! ∪ detect.aliases ∪ overrides 名;aliases = 上游进程别名,2026-09-27:
//! kimi-code 改写进程标题为 "kimi-code",`kimi -r` 重启后 ps 里不再叫
//! `kimi`;overrides 改名覆盖层 2026-09-13)即命中;argv0 是
//! 脚本运行时(node/deno/bun)时再允许 argv1 的 basename 命中(npm
//! 全局安装的 CLI 经 node shebang 启动,argv0 是 node、脚本路径在
//! argv1);argv1 basename 是通用名(main.mjs / cli.js)时兜底匹配
//! 脚本路径里 node_modules 下的包目录段(2026-10-13:npm `.ps1` shim
//! 在 PowerShell 进程内 spawn node、无 cmd.exe 中转,shim 规则无 token
//! 可提;包目录段候选 = effective_commands ∪ npm 包名茎,
//! node_modules 锚是同名目录的防误判闸)。
//! 不匹配任意 argv token——`vim kimi` 这类「编辑器打开同名
//! 文件」不得误判为前台白名单进程(review 2026-08-17)。
//!
//! 失败一律 None,不猜:识别失败 = 拒绝写入(spec §4.3)。
//!
//! Windows(2026-08-26 原生实现;首版 2026-08-24 曾整体 fail-closed):
//! ConPTY 无 tcgetpgrp / 前台进程组概念,用「会话 shell(pwsh /
//! powershell / git-bash)的进程树子树中存在白名单 CLI」近似 ——
//! FgDetectFd 持 shell 子进程 pid,sysinfo 快照枚举 pid/parent/exe/cmd
//! → proc_row_windows(basename + 小写 + 剥 .exe 归一)→
//! match_agent_in_subtree 向下 BFS(≤8 层)复用同一 row_matches_command
//! 白名单规则。识别机制不可用(无 pid / 快照失败)与「树内确无白名单
//! CLI」分开:DetectOutcome 三态,terminal_write 对两者都拒绝但
//! reason 区分;「识别失败 = 拒绝写入」原则不变。

use crate::pty::writer_store::FgDetectFd;

use super::catalog::{AgentEntry, Catalog};
use super::detect::AgyBinaryLookup;
use std::path::PathBuf;

/// `ps` 快照的一行。tokens = args 各 whitespace-token 的 basename。
pub struct ProcRow {
    pub pid: i32,
    pub ppid: i32,
    pub tokens: Vec<String>,
    /// 2026-09-11(H3):仅 Windows —— 来自 `.cmd`/`.bat`/`.ps1` 脚本路径的
    /// basename(剥后缀、小写)。npm 生成的 `.cmd` shim 调 node 时传真实
    /// 脚本路径(`dist/main.mjs`),argv1 的 basename 不是 CLI 名;但 shim
    /// 文件名本身(`kimi.cmd`)带 CLI 名。单独成列以便在**只匹配脚本文件
    /// 名**的前提下命中,不把 `notepad kimi` 这类普通参数误判。unix 恒空。
    pub shim_tokens: Vec<String>,
    /// 2026-10-13:argv0 ∈ SCRIPT_RUNTIMES 且 argv1 存在时,argv1(脚本
    /// 路径)按 `/` 与 `\` 切出的小写段列;否则空。npm `.ps1` shim 在
    /// PowerShell 进程内执行、直接 spawn node(无 cmd.exe 中转,shim_tokens
    /// 无 token 可提),脚本 basename 又多为通用名(main.mjs / cli.js),
    /// 此时唯一身份信号是路径里 node_modules 下的包目录段(见
    /// row_matches_command 的包段规则)。
    pub script_segments: Vec<String>,
    /// 原生快照要求当前 OS 进程证据。纯文本匹配夹具没有此字段的来源。
    pub native_command: Option<NativeProcessCommand>,
}

pub enum NativeProcessCommand {
    Unix,
    Windows {
        executable: Option<PathBuf>,
        interactive: Option<bool>,
        started_at: u64,
    },
}

/// `Clone`:terminal_write 测试用「注入假实现」模式持有
/// `Option<RunningAgent>` 并在每次 detect 调用时 clone 返回。
/// `PartialEq/Eq`:FgMatch(watcher 三态,2026-10-01)的比较携带它。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningAgent {
    pub agent_id: String,
    pub pid: i32,
}

fn normalize_unix_token(tok: &str) -> String {
    let base = tok.rsplit('/').next().unwrap_or(tok).trim();
    if let Some(split) = base.len().checked_sub(4).filter(|&i| i > 0) {
        if base.as_bytes()[split..].eq_ignore_ascii_case(b".exe") {
            return base[..split].to_string();
        }
    }
    base.to_string()
}

/// 解析 `ps -axo pid=,ppid=,args=` 输出。
/// 真实 ps 列间是「1 个分隔空格 + 右对齐填充空格」(如 `  104     1 ...`),
/// 必须按 split_whitespace 语义切列;args 的 tokens 直接取剩余迭代器。
pub fn parse_ps_table(text: &str) -> Vec<ProcRow> {
    text.lines()
        .filter_map(|line| {
            let mut it = line.split_whitespace();
            let pid: i32 = it.next()?.parse().ok()?;
            let ppid: i32 = it.next()?.parse().ok()?;
            let raw: Vec<&str> = it.collect();
            let tokens: Vec<String> = raw.iter().map(|t| normalize_unix_token(t)).collect();
            let script_segments = script_path_segments(tokens.first(), raw.get(1).copied());
            Some(ProcRow {
                pid,
                ppid,
                tokens,
                shim_tokens: Vec::new(),
                script_segments,
                native_command: None,
            })
        })
        .collect()
}

/// 由真实 NUL 切分的 Unix `argv` 构造 `ProcRow`，保留带空格的路径边界，
/// 同时对 basename 剥除 npm 原生硬链接二进制在 Unix 上常见的 `.exe` 后缀。
pub fn proc_row_unix(pid: i32, ppid: i32, args: &[String]) -> ProcRow {
    let tokens: Vec<String> = args.iter().map(|t| normalize_unix_token(t)).collect();
    let script_segments = script_path_segments(tokens.first(), args.get(1).map(String::as_str));
    ProcRow {
        pid,
        ppid,
        tokens,
        shim_tokens: Vec::new(),
        script_segments,
        native_command: None,
    }
}

fn refine_unix_row(row: &ProcRow) -> Option<ProcRow> {
    if !matches!(row.native_command, Some(NativeProcessCommand::Unix)) {
        return None;
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use kaya_agent_observer::native::{command_prefix, sample_process};

        let pid = u32::try_from(row.pid).ok()?;
        let sample = sample_process(pid)?;
        if sample.parent_pid as i32 != row.ppid {
            return None;
        }
        let prefix = command_prefix(sample.identity)?;
        if prefix.is_empty() {
            return None;
        }
        let mut refined = proc_row_unix(row.pid, row.ppid, &prefix);
        refined.native_command = Some(NativeProcessCommand::Unix);
        Some(refined)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// argv0 是这些脚本运行时之一时,才允许 argv1 的 basename 命中白名单
/// (npm 全局安装的 CLI 经 shebang 启动:argv0=node、脚本路径在 argv1)。
const SCRIPT_RUNTIMES: &[&str] = &["node", "deno", "bun"];

/// argv0 ∈ SCRIPT_RUNTIMES 且 argv1 存在时,把 argv1(原始脚本路径)按
/// `/` 与 `\` 切成小写段列;否则空(2026-10-13 包目录段匹配的数据源)。
fn script_path_segments(argv0: Option<&String>, argv1: Option<&str>) -> Vec<String> {
    let Some(argv0) = argv0 else {
        return Vec::new();
    };
    if !SCRIPT_RUNTIMES.contains(&argv0.as_str()) {
        return Vec::new();
    }
    let Some(argv1) = argv1 else {
        return Vec::new();
    };
    argv1
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase())
        .collect()
}

/// node_modules 包目录段:**最后一个** "node_modules" 段的下一节(若为
/// @scope 则再下一节)—— pnpm 嵌套布局(`node_modules/.pnpm/<pkg@ver>/
/// node_modules/<pkg>/…`)的身份段在最后一层,第一节是 ".pnpm" 不得误用。
fn script_package_segment(segments: &[String]) -> Option<&str> {
    let i = segments.iter().rposition(|s| s == "node_modules")?;
    let mut j = i + 1;
    if segments.get(j).is_some_and(|s| s.starts_with('@')) {
        j += 1;
    }
    segments.get(j).map(String::as_str)
}

/// 单行匹配规则(review 2026-08-17 收紧,防 `vim kimi` 类误判):
/// tokens 已是各 argv token 的 basename。
///   - argv0 == command → 命中(直接执行的二进制/脚本);
///   - argv0 ∈ SCRIPT_RUNTIMES 且 argv1 == command → 命中(shebang wrapper);
///   - argv0 ∈ SCRIPT_RUNTIMES 且 argv1 路径里 node_modules 下的包目录段
///     == command → 命中(2026-10-13:npm `.ps1` shim 无 cmd.exe 中转、
///     脚本 basename 是通用名时的兜底身份信号;node_modules 锚是
///     `node C:\project\kimi\index.js` 类同名目录的防误判闸);
///   - 其他 token 一律不看。
fn row_matches_command(row: &ProcRow, command: &str) -> bool {
    // 2026-09-11(H3):Windows npm `.cmd` shim 调 node 时 argv1 是真实脚本
    // 路径(main.mjs),argv1 规则命不中;但 shim 文件名(kimi.cmd)kaya
    // 已在 proc_row_windows 里剥后缀存入 shim_tokens。只匹配来自
    // .cmd/.bat/.ps1 **文件**的 token,故 `notepad kimi` 不会误判。
    if row.shim_tokens.iter().any(|t| t == command) {
        return true;
    }
    let Some(argv0) = row.tokens.first() else {
        return false;
    };
    if argv0 == command {
        return true;
    }
    SCRIPT_RUNTIMES.contains(&argv0.as_str())
        && (row.tokens.get(1).is_some_and(|t| t == command)
            || script_package_segment(&row.script_segments).is_some_and(|s| s == command))
}

/// 行 ↔ agent 条目匹配(2026-09-13 改名覆盖层):对条目的
/// effective_commands(builtin 名 ∪ aliases ∪ overrides 名)集合匹配,
/// 任一命中即命中该条目。argv0 basename / argv1 shebang / Windows shim
/// token 三套规则原样复用,只是从单值变集合;Windows 的 basename/小写/
/// 剥 .exe 归一在 proc_row_windows 侧完成,对别名与 override 名自动生效。
/// 2026-10-13:候选名再并入 npm 包名茎(npm_package_stems)—— 包目录段
/// 规则的候选,命令名与包名不一致的条目(opencode/opencode-ai)靠它归一。
fn row_matches_agent(row: &ProcRow, agent: &AgentEntry) -> bool {
    agent
        .effective_commands()
        .into_iter()
        .chain(agent.npm_package_stems())
        .any(|c| c != "agy" && row_matches_command(row, c))
}

/// 按 argv 边界判断原生 TUI。未识别的选项与位置参数都不能证明交互模式。
/// CLI 的 `--conversation` 等参数值可以带空格或恰好叫 `update`，因此不能查子串。
pub(crate) fn antigravity_interactive_args(args: &[String]) -> bool {
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        if arg == "--" {
            return args.next().is_none();
        }
        let Some(flag) = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-')) else {
            return false;
        };
        let (flag, inline) = flag
            .split_once('=')
            .map_or((flag, None), |(name, value)| (name, Some(value)));
        match flag {
            "c"
            | "continue"
            | "dangerously-skip-permissions"
            | "new-project"
            | "no-server"
            | "remote-agent"
            | "remote-control"
            | "sandbox"
            | "server" => {
                if !matches!(inline, None | Some("true" | "false")) {
                    return false;
                }
            }
            "add-dir" | "agent" | "conversation" | "effort" | "i" | "log-file" | "mode"
            | "model" | "project" | "prompt-interactive" | "r" | "resume" | "settings" => {
                if inline.or_else(|| args.next()).is_none() {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

enum AntigravityInvocation {
    Interactive,
    NonInteractive,
    Unverified,
    Other,
}

fn interactive_invocation(interactive: impl FnOnce() -> Option<bool>) -> AntigravityInvocation {
    match interactive() {
        Some(true) => AntigravityInvocation::Interactive,
        Some(false) => AntigravityInvocation::NonInteractive,
        None => AntigravityInvocation::Unverified,
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
pub(crate) fn is_agy_command_name(path: &std::path::Path, declared: &[&str]) -> bool {
    let Some(name) = path
        .file_name()
        .and_then(|s| s.to_str())
        .map(normalize_windows_token)
    else {
        return false;
    };
    name == "agy"
        || declared
            .iter()
            .any(|cmd| normalize_windows_token(cmd) == name)
}

fn classify_antigravity(
    lookup: &AgyBinaryLookup,
    entry: &AgentEntry,
    executable: &std::path::Path,
    candidate_from_args: bool,
    interactive: impl FnOnce() -> Option<bool>,
) -> AntigravityInvocation {
    let executable_name = executable.to_str().map(normalize_windows_token);
    let canonical_name = executable_name.as_deref() == Some("agy");
    let declared_name = executable_name
        .as_ref()
        .is_some_and(|name| entry.effective_commands().contains(&name.as_str()));
    if !candidate_from_args && !canonical_name && !declared_name {
        return AntigravityInvocation::Other;
    }
    if lookup.matches(entry, executable) {
        interactive_invocation(interactive)
    } else if canonical_name {
        AntigravityInvocation::Unverified
    } else {
        AntigravityInvocation::Other
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn classify_unlinked_antigravity(
    lookup: &AgyBinaryLookup,
    entry: &AgentEntry,
    exec_path: &std::path::Path,
    candidate_from_args: bool,
    interactive: impl FnOnce() -> Option<bool>,
) -> AntigravityInvocation {
    use std::collections::HashSet;

    if !exec_path.is_absolute() || exec_path.file_name().is_none() {
        return AntigravityInvocation::Unverified;
    }
    let mut chain = Vec::with_capacity(9);
    let mut visited = HashSet::new();
    let mut current = exec_path.to_path_buf();
    for hop in 0..=8 {
        if !visited.insert(current.clone()) {
            return AntigravityInvocation::Unverified;
        }
        chain.push(current.clone());
        match std::fs::read_link(&current) {
            Ok(target) => {
                if hop == 8 {
                    return AntigravityInvocation::Unverified;
                }
                current = if target.is_absolute() {
                    target
                } else {
                    match current.parent() {
                        Some(parent) => parent.join(target),
                        None => return AntigravityInvocation::Unverified,
                    }
                };
                if !current.is_absolute() || current.file_name().is_none() {
                    return AntigravityInvocation::Unverified;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::InvalidInput => break,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
            Err(_) => return AntigravityInvocation::Unverified,
        }
    }

    let declared = entry.effective_commands();
    let chain_has_agy_name = chain
        .iter()
        .any(|path| is_agy_command_name(path, &declared));
    if !candidate_from_args && !chain_has_agy_name {
        return AntigravityInvocation::Other;
    }
    for path in &chain {
        if lookup.matches(entry, path) {
            return interactive_invocation(interactive);
        }
    }

    if chain_has_agy_name {
        AntigravityInvocation::Unverified
    } else {
        AntigravityInvocation::Other
    }
}

fn antigravity_invocation(
    lookup: &AgyBinaryLookup,
    row: &ProcRow,
    entry: &AgentEntry,
    candidate_from_args: bool,
) -> Option<AntigravityInvocation> {
    match row.native_command.as_ref()? {
        NativeProcessCommand::Windows {
            executable,
            interactive,
            ..
        } => {
            return Some(classify_antigravity(
                lookup,
                entry,
                executable.as_deref()?,
                candidate_from_args,
                || *interactive,
            ));
        }
        NativeProcessCommand::Unix => {}
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use kaya_agent_observer::native::{
            command_arguments, process_executable, sample_process, ProcessExecutable,
        };

        let identity = sample_process(row.pid.try_into().ok()?)?;
        if identity.parent_pid as i32 != row.ppid {
            return None;
        }
        let executable = process_executable(identity.identity)?;
        let invocation = match &executable {
            ProcessExecutable::Live(path) => {
                classify_antigravity(lookup, entry, path, candidate_from_args, || {
                    let args = command_arguments(identity.identity)?;
                    Some(antigravity_interactive_args(args.get(1..)?))
                })
            }
            ProcessExecutable::UnlinkedExecPath(exec_path) => {
                classify_unlinked_antigravity(lookup, entry, exec_path, candidate_from_args, || {
                    let args = command_arguments(identity.identity)?;
                    Some(antigravity_interactive_args(args.get(1..)?))
                })
            }
        };
        if process_executable(identity.identity).as_ref() != Some(&executable) {
            return None;
        }
        Some(invocation)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    None
}

enum RowMatch<'a> {
    Agent(&'a AgentEntry),
    AntigravityNonTui,
    AntigravityUnverified,
    Other,
}

fn match_process<'a>(
    row: &ProcRow,
    catalog: &'a Catalog,
    lookup: &AgyBinaryLookup,
) -> RowMatch<'a> {
    let other_agent = catalog
        .agents
        .iter()
        .filter(|entry| entry.supports_programmatic_input())
        .find(|entry| row_matches_agent(row, entry));
    // AGY 的真实原生进程先于旧的命令别名判断，避免伪装 argv[0] 继承其他 Agent 能力。
    if let Some(entry) = catalog
        .agents
        .iter()
        .find(|entry| entry.is_antigravity_cli())
    {
        let command = row.tokens.first().map(String::as_str);
        let canonical_name = command == Some("agy");
        let candidate_from_args = canonical_name
            || other_agent.is_some()
            || command.is_some_and(|name| entry.effective_commands().contains(&name));
        match antigravity_invocation(lookup, row, entry, candidate_from_args) {
            Some(AntigravityInvocation::Interactive) => return RowMatch::Agent(entry),
            Some(AntigravityInvocation::NonInteractive) => return RowMatch::AntigravityNonTui,
            Some(AntigravityInvocation::Unverified) => return RowMatch::AntigravityUnverified,
            None if row.native_command.is_some() && candidate_from_args => {
                return RowMatch::AntigravityUnverified;
            }
            _ if canonical_name => return RowMatch::AntigravityUnverified,
            _ => {}
        }
    }
    other_agent.map_or(RowMatch::Other, RowMatch::Agent)
}

/// pgid 进程及其祖先链(≤8 层)匹配 collaborative 白名单。
/// 返回命中 agent 的(条目 id, 该进程的 pid)——不是调用时传入的 pgid。
/// 先辨认可观察的前台 CLI，再根据能力返回协作实例。
pub fn match_collaborative_agent(
    fg_pgid: i32,
    rows: &[ProcRow],
    catalog: &Catalog,
) -> Option<RunningAgent> {
    match match_foreground_verbose_impl(false, Some(fg_pgid), rows, catalog, None) {
        FgMatch::Agent(agent) if catalog.supports_programmatic_input(&agent.agent_id) => {
            Some(agent)
        }
        _ => None,
    }
}

/// watcher 专用的前台识别三态(2026-10-01):match_collaborative_agent 把
/// 「fg pgid 查无此 pid」(陈旧 fg pgid——前台进程组首领刚死、tty 的 fg
/// 指针不会自动复位)、「祖先链中途断链」与「确认无白名单 agent」一并压成
/// None。terminal_write 的 fail-closed 语义下这没问题(识别失败 = 拒绝
/// 写入),但 watcher 把持续的识别空洞当「agent 退出」去抖计数 —— 实测
/// kimi 2.1.1 启动期 20s 周期的识别空洞 90s 内造成 5 次 Exited/Appeared
/// 抖动(侧栏卡片闪没、实例号 #1→#5 虚增)。Unknown 轮次 watcher 整轮
/// 跳过(不迁状态、不计去抖、不发事件),真实退出(zsh 回前台 =
/// NoAgent)语义不变。terminal_write 链路仍走旧函数,契约不变。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FgMatch {
    Agent(RunningAgent),
    /// 确认无白名单 agent:fg pgid 解析得到真实进程、祖先链每一跳都在
    /// 快照里、链上无命中(典型:zsh 回前台)。退出判定唯一合法输入。
    NoAgent,
    /// 识别不确定:快照空洞 / 陈旧 pgid / 断链 / 无句柄。watcher 跳过。
    Unknown(FgUnknown),
}

/// 识别不确定的诊断:watcher 跳过该轮;src-tauri 侧 rate-limit 落 app_log。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FgUnknown {
    /// tcgetpgrp 拿到的 fg pgid;None = 连 pgid 都没拿到(无句柄/dup 失败)。
    pub pgid: Option<i32>,
    /// 稳定英文 token(app_log 过滤用):no_fg_handle / pgid_not_in_ps /
    /// chain_gap / chain_too_deep / root_not_in_ps。
    pub reason: &'static str,
}

/// Windows 与既有纯函数用例的匹配入口；真实 Unix PTY 必须提供 shell 边界。
#[cfg(any(test, windows))]
pub fn match_foreground_verbose(
    subtree: bool,
    pgid: Option<i32>,
    rows: &[ProcRow],
    catalog: &Catalog,
) -> FgMatch {
    match_foreground_verbose_impl(subtree, pgid, rows, catalog, None)
}

/// 真实 PTY 的前台识别：Unix 祖先链不得越过该会话的 shell。
pub fn match_foreground_verbose_in_pty(
    subtree: bool,
    pgid: Option<i32>,
    rows: &[ProcRow],
    catalog: &Catalog,
    shell_pid: Option<i32>,
) -> FgMatch {
    if pgid.is_none() {
        return FgMatch::Unknown(FgUnknown {
            pgid: None,
            reason: "no_fg_handle",
        });
    }
    if !subtree && shell_pid.is_none() {
        return FgMatch::Unknown(FgUnknown {
            pgid,
            reason: "shell_pid_unknown",
        });
    }
    match_foreground_verbose_impl(subtree, pgid, rows, catalog, shell_pid)
}

fn match_foreground_verbose_impl(
    subtree: bool,
    pgid: Option<i32>,
    rows: &[ProcRow],
    catalog: &Catalog,
    shell_pid: Option<i32>,
) -> FgMatch {
    let Some(pg) = pgid else {
        return FgMatch::Unknown(FgUnknown {
            pgid: None,
            reason: "no_fg_handle",
        });
    };
    if subtree {
        if !rows.iter().any(|r| r.pid == pg) {
            return FgMatch::Unknown(FgUnknown {
                pgid: Some(pg),
                reason: "root_not_in_ps",
            });
        }
        return match match_agent_in_subtree(pg, rows, catalog) {
            Some(a) => FgMatch::Agent(a),
            None => FgMatch::NoAgent,
        };
    }
    // unix:祖先链步行,区分「查无此 pid」(陈旧 fg pgid / 断链)与
    // 「真实进程链上无白名单」。
    let lookup = AgyBinaryLookup::default();
    let mut pid = pg;
    let mut collaborative = None;
    let mut antigravity = None;
    for _ in 0..8 {
        let Some(row) = rows.iter().find(|r| r.pid == pid) else {
            if shell_pid.is_none() {
                if let Some(agent) = antigravity.or(collaborative) {
                    return FgMatch::Agent(agent);
                }
            }
            return FgMatch::Unknown(FgUnknown {
                pgid: Some(pg),
                reason: if pid == pg {
                    "pgid_not_in_ps"
                } else {
                    "chain_gap"
                },
            });
        };
        let refined = refine_unix_row(row);
        let row = refined.as_ref().unwrap_or(row);
        match match_process(row, catalog, &lookup) {
            RowMatch::Agent(entry) if entry.is_antigravity_cli() => {
                antigravity.get_or_insert_with(|| RunningAgent {
                    agent_id: entry.id.clone(),
                    pid: row.pid,
                });
            }
            RowMatch::Agent(entry) if collaborative.is_none() => {
                collaborative = Some(RunningAgent {
                    agent_id: entry.id.clone(),
                    pid: row.pid,
                });
            }
            RowMatch::AntigravityNonTui | RowMatch::AntigravityUnverified => {
                return FgMatch::NoAgent
            }
            _ => {}
        }
        if shell_pid == Some(pid) {
            return antigravity
                .or(collaborative)
                .map_or(FgMatch::NoAgent, FgMatch::Agent);
        }
        if row.ppid <= 1 {
            if antigravity.is_some() && shell_pid.is_some_and(|shell| shell != row.ppid) {
                return FgMatch::Unknown(FgUnknown {
                    pgid: Some(pg),
                    reason: "shell_not_in_chain",
                });
            }
            return antigravity
                .or(collaborative)
                .map_or(FgMatch::NoAgent, FgMatch::Agent);
        }
        pid = row.ppid;
    }
    FgMatch::Unknown(FgUnknown {
        pgid: Some(pg),
        reason: "chain_too_deep",
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TerminalListProbe {
    Verified(
        FgMatch,
        Vec<(i32, i32, Vec<String>, Vec<String>, Vec<String>, u64)>,
    ),
    AntigravityExcluded,
    Unavailable,
}

/// 清单只接受完整的当前 PTY 进程链；遇单节点元数据/启动时间缺失时继续完成有界遍历，
/// 确保整条链或子树内任何 AGY 都能被检出。
pub(crate) fn terminal_list_probe(
    subtree: bool,
    pgid: i32,
    shell_pid: i32,
    rows: &[ProcRow],
    catalog: &Catalog,
) -> TerminalListProbe {
    use std::collections::{HashSet, VecDeque};
    let lookup = AgyBinaryLookup::default();
    let mut queue = VecDeque::from([(pgid, 0usize)]);
    let mut seen = HashSet::new();
    let mut evidence = Vec::new();
    let mut collaborative = None;
    let mut antigravity = None;
    let mut reached_shell = false;
    let mut unavailable = false;
    while let Some((pid, depth)) = queue.pop_front() {
        if depth > 8 || !seen.insert(pid) {
            unavailable = true;
            continue;
        }
        let Some(raw_row) = rows.iter().find(|row| row.pid == pid) else {
            unavailable = true;
            continue;
        };
        let refined = refine_unix_row(raw_row);
        let row = refined.as_ref().unwrap_or(raw_row);
        match match_process(row, catalog, &lookup) {
            RowMatch::AntigravityNonTui | RowMatch::AntigravityUnverified => {
                return TerminalListProbe::AntigravityExcluded;
            }
            RowMatch::Agent(entry) if entry.is_antigravity_cli() => {
                antigravity.get_or_insert_with(|| RunningAgent {
                    agent_id: entry.id.clone(),
                    pid,
                });
            }
            RowMatch::Agent(entry) if collaborative.is_none() => {
                collaborative = Some(RunningAgent {
                    agent_id: entry.id.clone(),
                    pid,
                });
            }
            _ => {}
        }
        let started = match &row.native_command {
            Some(NativeProcessCommand::Windows { started_at, .. }) => *started_at,
            Some(NativeProcessCommand::Unix) => crate::agents::instance::process_started_at(pid),
            None => 0,
        };
        if started == 0 || row.tokens.is_empty() || row.native_command.is_none() {
            unavailable = true;
        } else {
            evidence.push((
                pid,
                row.ppid,
                row.tokens.clone(),
                row.shim_tokens.clone(),
                row.script_segments.clone(),
                started,
            ));
        }
        if subtree {
            if pid == shell_pid {
                reached_shell = true;
            }
            for child in rows
                .iter()
                .filter(|child| child.ppid == pid && child.pid != pid)
            {
                queue.push_back((child.pid, depth + 1));
            }
        } else if pid == shell_pid {
            reached_shell = true;
            break;
        } else {
            if row.ppid <= 1 {
                unavailable = true;
                break;
            }
            queue.push_back((row.ppid, depth + 1));
        }
    }
    if unavailable || !reached_shell {
        return if antigravity.is_some() {
            TerminalListProbe::AntigravityExcluded
        } else {
            TerminalListProbe::Unavailable
        };
    }
    evidence.sort();
    TerminalListProbe::Verified(
        antigravity
            .or(collaborative)
            .map_or(FgMatch::NoAgent, FgMatch::Agent),
        evidence,
    )
}

/// 清单只接受完整的当前 PTY 进程链；AGY 候选无法确认时不投影。
pub(crate) fn terminal_list_evidence(
    subtree: bool,
    pgid: i32,
    shell_pid: i32,
    rows: &[ProcRow],
    catalog: &Catalog,
) -> Option<(
    FgMatch,
    Vec<(i32, i32, Vec<String>, Vec<String>, Vec<String>, u64)>,
)> {
    match terminal_list_probe(subtree, pgid, shell_pid, rows, catalog) {
        TerminalListProbe::Verified(fg, evidence) => Some((fg, evidence)),
        TerminalListProbe::AntigravityExcluded | TerminalListProbe::Unavailable => None,
    }
}

/// 前台识别的三态结果(2026-08-26):区分「树内/链上确无白名单 CLI」
/// (NoAgent)与「识别机制本身不可用(无 pid / 快照失败 / 平台不支持)」
/// (Unavailable)——两者都是 fail-closed 拒绝,但 terminal_write 的
/// Denied reason 应如实区分,便于用户/审计定位。
#[derive(Debug, Clone)]
pub enum DetectOutcome {
    Agent(RunningAgent),
    NoAgent,
    Unavailable,
}

/// Windows token 归一化:basename(同时认 `\` 与 `/` 分隔)→ 小写 →
/// 剥结尾 `.exe`(对齐 policy.rs table_base_key 的 Windows 查表归一
/// 语义:`.cmd` / `.ps1` 等其它后缀不剥)。
pub fn normalize_windows_token(tok: &str) -> String {
    let base = tok.rsplit(['\\', '/']).next().unwrap_or(tok);
    let lower = base.to_lowercase();
    lower
        .strip_suffix(".exe")
        .map(str::to_string)
        .unwrap_or(lower)
}

/// Windows 进程快照的一行:tokens = 归一化 exe(argv0)+ cmd[1..] 各
/// basename 归一化(cmd[0] 通常即 exe 自身,不重复入列;exe 缺失时退而
/// 用 cmd[0] 作 argv0)。npm 全局 CLI 的 node shim 形态:exe=node.exe →
/// "node"、cmd[1] 是脚本路径 → basename 命中 SCRIPT_RUNTIMES 的 argv1
/// 规则,row_matches_command 原样复用。
pub fn proc_row_windows(pid: i32, ppid: i32, exe: &str, cmd: &[String]) -> ProcRow {
    let exe_tok = normalize_windows_token(exe);
    let argv0 = if exe_tok.is_empty() {
        cmd.first().map(|c| normalize_windows_token(c))
    } else {
        Some(exe_tok)
    };
    let tokens: Vec<String> = argv0
        .into_iter()
        .filter(|t| !t.is_empty())
        .chain(cmd.iter().skip(1).map(|t| normalize_windows_token(t)))
        .collect();
    // 2026-09-11(H3):扫描 exe + 全部 cmd token,收集 `.cmd`/`.bat`/`.ps1`
    // 脚本文件的 basename(剥后缀、小写)—— npm `.cmd` shim 的 CLI 名
    // 只能从这里命中(见 row_matches_command)。
    let shim_tokens: Vec<String> = std::iter::once(exe)
        .chain(cmd.iter().map(String::as_str))
        .filter_map(windows_shim_stem)
        .collect();
    // 2026-10-13:node 形态补脚本路径段列(npm `.ps1` shim 直连 node 时
    // 包目录段匹配的数据源;argv0 非脚本运行时恒空)。
    let script_segments = script_path_segments(tokens.first(), cmd.get(1).map(String::as_str));
    ProcRow {
        pid,
        ppid,
        tokens,
        shim_tokens,
        script_segments,
        native_command: Some(NativeProcessCommand::Windows {
            executable: (!exe.is_empty()).then(|| PathBuf::from(exe)),
            interactive: cmd.get(1..).map(antigravity_interactive_args),
            started_at: 0,
        }),
    }
}

/// `.cmd`/`.bat`/`.ps1` 脚本路径 → 剥后缀的小写 basename;其它返回 None。
/// 纯函数(Windows 前台识别 H3 修复, macOS host 可测)。
pub fn windows_shim_stem(raw: &str) -> Option<String> {
    let base = raw.rsplit(['\\', '/']).next().unwrap_or(raw);
    let lower = base.to_ascii_lowercase();
    [".cmd", ".bat", ".ps1"]
        .into_iter()
        .find_map(|suf| lower.strip_suffix(suf))
        .filter(|stem| !stem.is_empty())
        .map(str::to_string)
}

/// 子树匹配(Windows 前台识别的近似语义,2026-08-26):从 root(会话
/// shell 子进程)的子女(ppid 链向下)BFS,深度 ≤8(与祖先链同上限,
/// depth 0 = root;深度 8 的节点只检查不再展开,顺带防 ppid 环),
/// 逐进程复用 row_matches_command;root 自身也检查(幂等无害,
/// pwsh/powershell 不在白名单)。未命中 → None,不猜。
pub fn match_agent_in_subtree(
    root_pid: i32,
    rows: &[ProcRow],
    catalog: &Catalog,
) -> Option<RunningAgent> {
    use std::collections::{HashMap, VecDeque};
    // O(N) 索引:pid → row,避免 BFS 中对 rows 的线性查找(review 2026-08-26)。
    let by_pid: HashMap<i32, &ProcRow> = rows.iter().map(|r| (r.pid, r)).collect();
    // 子节点索引:ppid → [row],避免每次扫描全表(review 2026-08-26)。
    let mut by_ppid: HashMap<i32, Vec<&ProcRow>> = HashMap::new();
    for row in rows {
        by_ppid.entry(row.ppid).or_default().push(row);
    }
    let mut queue: VecDeque<(i32, u32)> = VecDeque::from([(root_pid, 0)]);
    let mut match_found = None;
    let lookup = AgyBinaryLookup::default();
    let mut unverified_antigravity = false;
    while let Some((pid, depth)) = queue.pop_front() {
        let Some(row) = by_pid.get(&pid).copied() else {
            continue;
        };
        match match_process(row, catalog, &lookup) {
            RowMatch::Agent(entry) if entry.is_antigravity_cli() => {
                // ConPTY 无前台进程组。若同一棵树还有协作 CLI，优先保留 AGY 的输入边界。
                return Some(RunningAgent {
                    agent_id: entry.id.clone(),
                    pid: row.pid,
                });
            }
            RowMatch::Agent(entry) if match_found.is_none() => {
                match_found = Some(RunningAgent {
                    agent_id: entry.id.clone(),
                    pid: row.pid,
                });
            }
            RowMatch::AntigravityNonTui => continue,
            RowMatch::AntigravityUnverified => {
                unverified_antigravity = true;
                continue;
            }
            _ => {}
        }
        if depth >= 8 {
            continue;
        }
        if let Some(children) = by_ppid.get(&pid) {
            for child in children {
                queue.push_back((child.pid, depth + 1));
            }
        }
    }
    if unverified_antigravity {
        None
    } else {
        match_found
    }
}

/// 全量进程快照(cfg 分流,一次调用 N 个 tab 共享):
/// unix = `ps -axo pid=,ppid=,args=`;windows = sysinfo 只刷 process;
/// 其余非 unix = 空(识别链 fail-closed)。任何失败 → 空 Vec,不猜。
#[cfg(unix)]
pub fn process_snapshot() -> Vec<ProcRow> {
    // .output() 会 drain 管道 —— detect.rs::run_version 的 try_wait
    // 轮询模式对全量 ps 输出有管道撑爆卡死的风险,这里必须 output()。
    std::process::Command::new("ps")
        .args(["-axo", "pid=,ppid=,args="])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| {
            let mut rows = parse_ps_table(&s);
            for row in &mut rows {
                row.native_command = Some(NativeProcessCommand::Unix);
            }
            rows
        })
        .unwrap_or_default()
}

/// IO 薄壳(cfg(windows)):sysinfo 枚举进程 → proc_row_windows。
/// 只刷 process 信息(new_with_specifics + RefreshKind::nothing,
/// 避免 CPU/内存/磁盘等全量系统信息开销)。host(macOS)不编译本函数,
/// 由 CI windows-latest 与交叉 check 覆盖。
#[cfg(windows)]
fn process_snapshot_windows() -> Vec<ProcRow> {
    use sysinfo::{Pid, ProcessRefreshKind, RefreshKind, System, UpdateKind};
    // 仅刷新 exe/cmd(构造进程行所需),parent 来自进程初次枚举的
    // PROCESSENTRY32W,不需要额外 refresh kind。
    let proc_kind = ProcessRefreshKind::nothing()
        .with_exe(UpdateKind::OnlyIfNotSet)
        .with_cmd(UpdateKind::OnlyIfNotSet);
    let sys = System::new_with_specifics(RefreshKind::nothing().with_processes(proc_kind));
    sys.processes()
        .iter()
        .map(|(pid, p)| {
            let exe = p
                .exe()
                .map(|e| e.to_string_lossy().into_owned())
                .unwrap_or_default();
            let cmd: Vec<String> = p
                .cmd()
                .iter()
                .map(|s| s.to_string_lossy().into_owned())
                .collect();
            let mut row = proc_row_windows(
                pid.as_u32() as i32,
                p.parent().map(Pid::as_u32).unwrap_or(0) as i32,
                &exe,
                &cmd,
            );
            if let Some(NativeProcessCommand::Windows { started_at, .. }) = &mut row.native_command
            {
                *started_at = p.start_time();
            }
            row
        })
        .collect()
}

#[cfg(windows)]
pub fn process_snapshot() -> Vec<ProcRow> {
    process_snapshot_windows()
}

#[cfg(not(any(unix, windows)))]
pub fn process_snapshot() -> Vec<ProcRow> {
    Vec::new()
}

/// 执行侧(unix):`foreground_anchor_pid_for_fd` + ps。任何一步失败 → None。
#[cfg(unix)]
pub fn foreground_agent(fd: &FgDetectFd, catalog: &Catalog) -> Option<RunningAgent> {
    let pgid = super::instance::foreground_anchor_pid_for_fd(fd)?;
    let shell_pid = fd.shell_pid().map(|pid| pid as i32);
    let rows = process_snapshot();
    match match_foreground_verbose_in_pty(false, Some(pgid), &rows, catalog, shell_pid) {
        FgMatch::Agent(agent) => Some(agent),
        _ => None,
    }
}

/// 前台识别主入口(terminal_write 校验链用),三态见 DetectOutcome。
/// unix:包装 foreground_agent(Some → Agent / None → NoAgent;该实现
/// 内部已把 ps/tcgetpgrp 失败归并进 None,无法细分,按 NoAgent 报)。
#[cfg(unix)]
pub fn foreground_agent_outcome(fd: &FgDetectFd, catalog: &Catalog) -> DetectOutcome {
    match foreground_agent(fd, catalog) {
        Some(a) => DetectOutcome::Agent(a),
        None => DetectOutcome::NoAgent,
    }
}

/// windows:shell pid 缺失 → Unavailable;快照为空(sysinfo 枚举失败)
/// → Unavailable;子树匹配命中 → Agent,未命中 → NoAgent。
#[cfg(windows)]
pub fn foreground_agent_outcome(fd: &FgDetectFd, catalog: &Catalog) -> DetectOutcome {
    let Some(pid) = fd.shell_pid() else {
        return DetectOutcome::Unavailable;
    };
    let rows = process_snapshot_windows();
    if rows.is_empty() {
        return DetectOutcome::Unavailable;
    }
    match match_agent_in_subtree(pid as i32, &rows, catalog) {
        Some(a) => DetectOutcome::Agent(a),
        None => DetectOutcome::NoAgent,
    }
}

/// 其余非 unix:无识别机制,fail-closed(恒 Unavailable)。
#[cfg(not(any(unix, windows)))]
pub fn foreground_agent_outcome(_fd: &FgDetectFd, _catalog: &Catalog) -> DetectOutcome {
    DetectOutcome::Unavailable
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::catalog::load_catalog_from;

    #[test]
    fn terminal_list_windows_evidence_requires_complete_non_private_tree() {
        let catalog = load_catalog_from(None);
        let row = |pid, parent, exe: &str| {
            let mut row = proc_row_windows(pid, parent, exe, &[exe.into()]);
            if let Some(NativeProcessCommand::Windows { started_at, .. }) = &mut row.native_command
            {
                *started_at = pid as u64;
            }
            row
        };
        let shell = || row(100, 1, "pwsh.exe");
        let cases = [
            (vec![shell()], Some("shell")),
            (vec![shell(), row(200, 100, "kimi.exe")], Some("kimi-code")),
            (vec![shell(), row(200, 100, "agy.exe")], None),
            (vec![row(200, 100, "kimi.exe")], None),
        ];
        for (rows, expected) in cases {
            let outcome = terminal_list_evidence(true, 100, 100, &rows, &catalog);
            match expected {
                Some("shell") => assert!(matches!(outcome, Some((FgMatch::NoAgent, _)))),
                Some(id) => assert!(
                    matches!(outcome, Some((FgMatch::Agent(agent), _)) if agent.agent_id == id)
                ),
                None => assert!(outcome.is_none()),
            }
        }
        let missing = vec![row(200, 999, "pwsh.exe")];
        assert!(terminal_list_evidence(false, 200, 100, &missing, &catalog).is_none());
    }

    #[test]
    fn agy_argv_distinguishes_interactive_terminal_sessions_from_cli_utilities() {
        let cases: &[(&[&str], bool)] = &[
            (&[], true),
            (&["-c"], true),
            (&["--conversation", "saved-id"], true),
            (&["--prompt-interactive=agy update"], true),
            (
                &["--settings", r#"{"path":"folder with spaces"}"#, "-c"],
                true,
            ),
            (&["--no-server"], true),
            (&["--server"], true),
            (&["--no-server=true", "-c"], true),
            (&["--server=false"], true),
            (&["--server=http://127.0.0.1:4400"], false),
            (&["--no-server=invalid"], false),
            (&["server", "start"], false),
            (&["agentview"], false),
            (&["--model", "gemini", "-p", "prompt"], false),
            (&["--print=prompt"], false),
            (&["--prompt", "prompt"], false),
            (&["acp", "--stdio"], false),
            (&["update"], false),
            (&["remote-control", "start"], false),
            (&["install"], false),
            (&["--help"], false),
            (&["--version"], false),
            (&["--conversation"], false),
        ];
        for (args, interactive) in cases {
            let args: Vec<_> = args.iter().map(|arg| arg.to_string()).collect();
            assert_eq!(
                antigravity_interactive_args(&args),
                *interactive,
                "{args:?}"
            );
        }
    }

    #[test]
    fn agy_live_rows_with_only_a_collaborative_argv0_cannot_establish_identity() {
        let catalog = catalog();
        let mut rows = parse_ps_table("1 0 zsh\n2147483647 1 codex\n");
        rows[1].native_command = Some(NativeProcessCommand::Unix);
        assert_eq!(
            match_foreground_verbose_in_pty(false, Some(i32::MAX), &rows, &catalog, Some(1)),
            FgMatch::NoAgent,
        );

        let windows = [
            proc_row_windows(100, 4, "pwsh.exe", &["pwsh.exe".into()]),
            proc_row_windows(101, 100, "", &["codex.exe".into()]),
        ];
        assert!(match_agent_in_subtree(100, &windows, &catalog).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn agy_is_observed_in_its_pty_and_has_priority_over_collaborative_matches() {
        use crate::agents::catalog::ANTIGRAVITY_CLI_ID;
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let cli = temp.path().join("agy.exe");
        std::fs::write(
            &cli,
            "#!/bin/sh\nprintf '  --conversation   Resume by ID\\n  acp   Start the Agent Client Protocol (ACP) stdio server\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut catalog = catalog();
        // 固定测试搜索位置，避免依赖本机安装或修改进程 PATH。
        let exe = cli.to_str().unwrap();
        catalog
            .agents
            .iter_mut()
            .find(|entry| entry.is_antigravity_cli())
            .unwrap()
            .detect
            .command = exe.into();
        let rows_for = |args: &[&str], exe: &str| {
            let command: Vec<_> = std::iter::once(exe)
                .chain(args.iter().copied())
                .map(str::to_string)
                .collect();
            vec![
                proc_row_windows(100, 4, "pwsh.exe", &["pwsh.exe".into()]),
                proc_row_windows(101, 100, "codex.exe", &["codex.exe".into()]),
                proc_row_windows(102, 101, exe, &command),
            ]
        };
        let expected = RunningAgent {
            agent_id: ANTIGRAVITY_CLI_ID.into(),
            pid: 102,
        };
        let mut rows = rows_for(&["--conversation", "current-id"], exe);
        assert_eq!(
            match_agent_in_subtree(100, &rows, &catalog),
            Some(expected.clone())
        );
        rows.push(proc_row_windows(
            103,
            102,
            "claude.exe",
            &["claude.exe".into()],
        ));
        assert_eq!(
            match_foreground_verbose_in_pty(false, Some(103), &rows, &catalog, Some(100)),
            FgMatch::Agent(expected.clone()),
        );
        assert!(match_collaborative_agent(103, &rows, &catalog).is_none());
        rows[2].tokens[0] = "codex".into();
        assert_eq!(
            match_foreground_verbose_in_pty(false, Some(102), &rows, &catalog, Some(100)),
            FgMatch::Agent(expected),
        );

        for args in [&["acp"][..], &["update"][..], &["--prompt", "hello"][..]] {
            let rows = rows_for(args, exe);
            assert_eq!(
                match_foreground_verbose_in_pty(false, Some(102), &rows, &catalog, Some(100)),
                FgMatch::NoAgent,
            );
            assert_eq!(
                match_agent_in_subtree(100, &rows, &catalog)
                    .unwrap()
                    .agent_id,
                "codex"
            );
        }
        let old_ide = rows_for(&[], r"C:\legacy\agy.exe");
        assert_eq!(
            match_foreground_verbose_in_pty(false, Some(102), &old_ide, &catalog, Some(100)),
            FgMatch::NoAgent,
        );
        assert_eq!(match_agent_in_subtree(100, &old_ide, &catalog), None);
        assert_eq!(match_agent_in_subtree(400, &rows, &catalog), None);
    }

    // 列间空格采用真实 ps 的右对齐填充形态(多空格),不是整齐的单空格
    const PS_SAMPLE: &str = "\
  501     1 /sbin/launchd
 8151   999 zsh
 8152  8151 node /opt/homebrew/bin/claude
 9000  8151 /usr/bin/vim
 9100  8152 bash
 9200   999 node /Users/x/.nvm/bin/kimi
 9300  8151 vim kimi
 9400  8151 bash kimi
";

    fn catalog() -> Catalog {
        load_catalog_from(None)
    }

    /// 改名覆盖层测试夹具(2026-09-13):builtin catalog + 给 claude-code
    /// 注入 override 名 "myclaude"(等价于 load_catalog_with 注入后的形态)。
    fn catalog_with_claude_alias() -> Catalog {
        let mut c = load_catalog_from(None);
        let claude = c.agents.iter_mut().find(|a| a.id == "claude-code").unwrap();
        claude.extra_commands = vec!["myclaude".into()];
        c
    }

    #[test]
    fn parse_ps_table_extracts_basenames() {
        let rows = parse_ps_table(PS_SAMPLE);
        assert_eq!(rows.len(), 8, "PS_SAMPLE 8 行应全部解析出,不允许静默丢行");
        let claude = rows.iter().find(|r| r.pid == 8152).unwrap();
        assert_eq!(claude.ppid, 8151);
        assert!(claude.tokens.contains(&"node".to_string()));
        assert!(claude.tokens.contains(&"claude".to_string()));
    }

    #[test]
    fn matches_wrapper_process_by_script_argv1() {
        // claude 经 node shebang 启动:argv0=node(脚本运行时),脚本路径在 argv1
        let rows = parse_ps_table(PS_SAMPLE);
        let hit = match_collaborative_agent(8152, &rows, &catalog()).unwrap();
        assert_eq!(hit.agent_id, "claude-code");
        assert_eq!(hit.pid, 8152);
    }

    #[test]
    fn matches_via_ancestor_chain() {
        // 前台是 agent 内嵌的 bash(9100),其祖先 8152 是 claude
        let rows = parse_ps_table(PS_SAMPLE);
        let hit = match_collaborative_agent(9100, &rows, &catalog()).unwrap();
        assert_eq!(hit.agent_id, "claude-code");
        assert_eq!(hit.pid, 8152, "返回命中 agent 的 pid,不是前台 bash 的");
    }

    #[test]
    fn vim_and_idle_shell_are_not_matched() {
        let rows = parse_ps_table(PS_SAMPLE);
        assert!(
            match_collaborative_agent(9000, &rows, &catalog()).is_none(),
            "vim 不在白名单"
        );
        assert!(
            match_collaborative_agent(8151, &rows, &catalog()).is_none(),
            "空闲 shell 不匹配"
        );
        assert!(
            match_collaborative_agent(99999, &rows, &catalog()).is_none(),
            "未知 pgid 不匹配"
        );
    }

    #[test]
    fn vim_kimi_arg_is_not_matched() {
        // review 2026-08-17 回归:`vim kimi` 是「编辑器打开同名文件」,
        // argv1 的 kimi 只是参数,不得误判前台为白名单 CLI——否则授权后
        // terminal_write 会把字节敲进 vim。祖先链 8151(zsh)→ 999(不在
        // 快照)也无命中。
        let rows = parse_ps_table(PS_SAMPLE);
        assert!(match_collaborative_agent(9300, &rows, &catalog()).is_none());
    }

    #[test]
    fn argv1_only_counts_under_script_runtime() {
        // argv1 匹配只在 argv0 是 node/deno/bun 时成立:`bash kimi` 的
        // kimi 是 bash 的参数/脚本,不构成白名单前台。
        let rows = parse_ps_table(PS_SAMPLE);
        assert!(match_collaborative_agent(9400, &rows, &catalog()).is_none());
        // 对照:node 起 kimi 脚本仍然命中(既有合法路径)
        let hit = match_collaborative_agent(9200, &rows, &catalog()).unwrap();
        assert_eq!(hit.agent_id, "kimi-code");
    }

    #[test]
    fn kimi_proctitle_rewrite_matches_via_alias() {
        // 2026-09-27 回归:kimi-code 二进制启动即 `process.title =
        // "kimi-code"`,`kimi -r <session-id>` 恢复会话时 argv 够长、
        // proctitle 覆写成功,ps 里 argv0 显示 `kimi-code`(尾随空格是
        // 覆写填充,split_whitespace 自然剥掉)。白名单只认 `kimi` 时
        // 该 pane 的 watcher 永久静默(appeared/busy/idle 全停)。
        let rows = parse_ps_table(
            "  501     1 /sbin/launchd\n\
             \x20 8151   999 zsh\n\
             \x20 9500  8151 kimi-code  \n",
        );
        let hit = match_collaborative_agent(9500, &rows, &catalog()).unwrap();
        assert_eq!(hit.agent_id, "kimi-code");
        assert_eq!(hit.pid, 9500);
    }

    #[test]
    fn ancestor_walk_is_bounded() {
        // 1..20 纯环:ppid 均 >1,第一跳不会因 ppid<=1 提前退出,
        // 也没有未知 pid 出口 —— 若无 8 层上限本测试将死循环挂起。
        let mut rows: Vec<ProcRow> = (1..=20_i32)
            .map(|i| ProcRow {
                pid: i,
                ppid: if i == 1 { 20 } else { i - 1 },
                tokens: vec!["sh".into()],
                shim_tokens: Vec::new(),
                script_segments: Vec::new(),
                native_command: None,
            })
            .collect();
        // claude 埋在环深处(从起点 20 需 19 跳才到 pid=1),超 8 层上限不得命中
        rows[0].tokens = vec!["claude".into()];
        assert!(match_collaborative_agent(20, &rows, &catalog()).is_none());
    }

    // ---- watcher 三态(verbose)前台识别(2026-10-01)----
    // 背景:旧版 match_collaborative_agent 把「fg pgid 查无此 pid」(陈旧
    // fg pgid——前台进程组首领刚死、tty 的 fg 指针不会自动复位)与「祖先
    // 链中途断链」同「确认无白名单 agent」一并压成 None。terminal_write
    // 的 fail-closed 语义下这没问题,但 watcher 把持续的识别空洞当退出
    // 去抖计数 —— 实测 kimi 2.1.1 启动期 20s 周期的识别空洞在 90s 内
    // 造成 5 次 Exited/Appeared 抖动,侧栏卡片闪没、实例号 #1→#5 虚增。

    #[test]
    fn verbose_stale_pgid_is_unknown_not_no_agent() {
        let rows = parse_ps_table(PS_SAMPLE);
        assert_eq!(
            match_foreground_verbose(false, Some(99999), &rows, &catalog()),
            FgMatch::Unknown(FgUnknown {
                pgid: Some(99999),
                reason: "pgid_not_in_ps"
            }),
            "陈旧 fg pgid 必须报 Unknown,不能当「确认无 agent」"
        );
    }

    #[test]
    fn verbose_chain_gap_is_unknown() {
        // 9000(vim)ppid=8151(zsh)在表,8151 的 ppid=999 不在表:断链。
        let rows = parse_ps_table(PS_SAMPLE);
        assert_eq!(
            match_foreground_verbose(false, Some(9000), &rows, &catalog()),
            FgMatch::Unknown(FgUnknown {
                pgid: Some(9000),
                reason: "chain_gap"
            })
        );
    }

    #[test]
    fn verbose_confirmed_shell_chain_is_no_agent() {
        // 每一跳都在快照里(zsh → launchd)、全程无白名单 = 唯一合法的
        // 「确认无 agent」,退出判定只认它。
        let rows = parse_ps_table(
            "  501     1 /sbin/launchd\n\
             \x20 8151   501 zsh\n",
        );
        assert_eq!(
            match_foreground_verbose(false, Some(8151), &rows, &catalog()),
            FgMatch::NoAgent
        );
    }

    #[test]
    fn pty_shell_boundary_rejects_outer_agent_but_keeps_real_child_agent() {
        let rows = parse_ps_table(
            "  501     1 /sbin/launchd\n\
             \x20 47135   501 node /Users/test/.kimi-code/bin/kimi\n\
             \x20 63002 47135 kaya\n\
             \x20 63965 63002 zsh\n\
             \x20 64150 63965 node /Users/test/.kimi-code/bin/kimi\n",
        );
        assert_eq!(
            match_foreground_verbose_in_pty(false, Some(63965), &rows, &catalog(), Some(63965)),
            FgMatch::NoAgent,
            "启动 Kaya 的外层 Kimi 不属于这个 PTY"
        );
        assert!(matches!(
            match_foreground_verbose_in_pty(false, Some(64150), &rows, &catalog(), Some(63965)),
            FgMatch::Agent(ref agent) if agent.agent_id == "kimi-code" && agent.pid == 64150
        ));
    }

    #[test]
    fn verbose_hits_match_legacy_semantics() {
        let rows = parse_ps_table(PS_SAMPLE);
        assert!(
            matches!(
                match_foreground_verbose(false, Some(8152), &rows, &catalog()),
                FgMatch::Agent(ref a) if a.agent_id == "claude-code" && a.pid == 8152
            ),
            "直接命中(claude wrapper)"
        );
        assert!(
            matches!(
                match_foreground_verbose(false, Some(9100), &rows, &catalog()),
                FgMatch::Agent(ref a) if a.agent_id == "claude-code" && a.pid == 8152
            ),
            "祖先链命中(前台 bash → claude)"
        );
        assert!(
            matches!(
                match_foreground_verbose(false, Some(9200), &rows, &catalog()),
                FgMatch::Agent(ref a) if a.agent_id == "kimi-code"
            ),
            "node 起 kimi 脚本命中"
        );
    }

    #[test]
    fn verbose_no_handle_is_unknown() {
        let rows = parse_ps_table(PS_SAMPLE);
        assert_eq!(
            match_foreground_verbose(false, None, &rows, &catalog()),
            FgMatch::Unknown(FgUnknown {
                pgid: None,
                reason: "no_fg_handle"
            })
        );
    }

    #[test]
    fn verbose_cycle_is_unknown_not_hang() {
        // 超 8 层的环:旧版 None(「不猜」),verbose 归 Unknown —— 异常
        // 链不是「确认无 agent」的证据。
        let rows: Vec<ProcRow> = (1..=20_i32)
            .map(|i| ProcRow {
                pid: i,
                ppid: if i == 1 { 20 } else { i - 1 },
                tokens: vec!["sh".into()],
                shim_tokens: Vec::new(),
                script_segments: Vec::new(),
                native_command: None,
            })
            .collect();
        assert!(matches!(
            match_foreground_verbose(false, Some(20), &rows, &catalog()),
            FgMatch::Unknown(FgUnknown {
                reason: "chain_too_deep",
                ..
            })
        ));
    }

    #[test]
    fn verbose_subtree_root_missing_is_unknown() {
        // Windows 形态:sysinfo 快照失败(空表)时 root 缺席 —— 旧版全部
        // tab 翻 None = 集体误报退出;verbose 报 Unknown。root 在表但子树
        // 无白名单才是 NoAgent。
        let rows = vec![proc_row_windows(
            100,
            4,
            r"C:\Program Files\PowerShell\7\pwsh.exe",
            &[r"C:\Program Files\PowerShell\7\pwsh.exe".into()],
        )];
        assert!(matches!(
            match_foreground_verbose(true, Some(100), &[], &catalog()),
            FgMatch::Unknown(FgUnknown {
                reason: "root_not_in_ps",
                ..
            })
        ));
        assert_eq!(
            match_foreground_verbose(true, Some(100), &rows, &catalog()),
            FgMatch::NoAgent
        );
    }

    // ---- Windows 子树识别纯函数(mac host 可测;2026-08-26)----
    // 样本形态参照 PS_SAMPLE:pid/ppid + exe 全路径 + cmd argv
    // (sysinfo 枚举出来的原始形态),100 = pwsh 会话 shell(子树根)。

    #[test]
    fn normalize_windows_token_strips_exe_and_lowercases() {
        assert_eq!(
            normalize_windows_token(r"C:\Tools\OpenCode\OpenCode.EXE"),
            "opencode"
        );
        assert_eq!(normalize_windows_token("node"), "node");
        assert_eq!(
            normalize_windows_token("/usr/bin/Claude.exe"),
            "claude",
            "basename 同时认 / 与 \\ 分隔"
        );
        assert_eq!(
            normalize_windows_token("kimi.cmd"),
            "kimi.cmd",
            "只剥 .exe,.cmd/.ps1 不剥"
        );
        assert_eq!(normalize_windows_token("pwsh"), "pwsh");
    }

    #[test]
    fn proc_row_windows_tokens_normalize_exe_and_cmd_tail() {
        let row = proc_row_windows(
            200,
            100,
            r"C:\node\node.exe",
            &[
                r"C:\node\node.exe".to_string(),
                r"C:\Users\x\.nvm\bin\kimi".to_string(),
            ],
        );
        assert_eq!(row.tokens, vec!["node".to_string(), "kimi".to_string()]);
        assert!(row.shim_tokens.is_empty());
    }

    #[test]
    fn windows_shim_stem_strips_cmd_bat_ps1() {
        assert_eq!(
            windows_shim_stem(r"C:\Users\x\AppData\Roaming\npm\kimi.cmd").as_deref(),
            Some("kimi")
        );
        assert_eq!(windows_shim_stem("KIMI.CMD").as_deref(), Some("kimi"));
        assert_eq!(
            windows_shim_stem(r"C:\Git\bin\foo.ps1").as_deref(),
            Some("foo")
        );
        assert_eq!(windows_shim_stem(r"C:\x\kimi.exe"), None);
        assert_eq!(windows_shim_stem("kimi"), None);
        assert_eq!(windows_shim_stem(".cmd"), None);
    }

    #[test]
    fn windows_foreground_matches_npm_cmd_shim_for_js_bin_cli() {
        // 2026-09-11(H3)真实形态:kimi-code 的 npm bin 目标是
        // `dist/main.mjs`,`.cmd` shim 调 node 时 argv1 basename =
        // "main.mjs"(≠ "kimi")。旧规则(仅 argv0 / argv1)命不中,Windows
        // 上 kimi-code tab 被判 NoAgent。树:pwsh(100) → cmd /c kimi.cmd
        // (200) → node main.mjs(300)。
        let rows = vec![
            proc_row_windows(
                100,
                4,
                r"C:\Program Files\PowerShell\7\pwsh.exe",
                &[r"C:\Program Files\PowerShell\7\pwsh.exe".into()],
            ),
            proc_row_windows(
                200,
                100,
                r"C:\WINDOWS\system32\cmd.exe",
                &[
                    r"C:\WINDOWS\system32\cmd.exe".into(),
                    "/d".into(),
                    "/s".into(),
                    "/c".into(),
                    r"C:\Users\x\AppData\Roaming\npm\kimi.cmd".into(),
                ],
            ),
            proc_row_windows(
                300,
                200,
                r"C:\Program Files\nodejs\node.exe",
                &[
                    r"C:\Program Files\nodejs\node.exe".into(),
                    r"C:\Users\x\AppData\Roaming\npm\node_modules\@moonshot-ai\kimi-code\dist\main.mjs".into(),
                ],
            ),
        ];
        let hit = match_agent_in_subtree(100, &rows, &catalog()).unwrap();
        assert_eq!(hit.agent_id, "kimi-code");
    }

    #[test]
    fn windows_foreground_matches_npm_ps1_shim_via_package_dir_segment() {
        // 2026-10-13 实报形态(本机进程快照取证):PowerShell 里敲 `kimi`
        // 走 npm 的 `kimi.ps1` shim —— .ps1 在 PowerShell 进程内执行、
        // 直接 spawn node,进程树里**没有 cmd.exe 中转**(H3 的 .cmd shim
        // 规则无 token 可提),argv1 basename 是通用名 "main.mjs"(argv1
        // 规则命不中),Windows 又无 proctitle 改写。唯一身份信号:脚本
        // 路径里 node_modules 下的包目录段 "kimi-code"。树:pwsh(100)
        // → node main.mjs(200)直连。
        let rows = vec![
            proc_row_windows(
                100,
                4,
                r"C:\WINDOWS\System32\WindowsPowerShell\v1.0\powershell.exe",
                &[r"C:\WINDOWS\System32\WindowsPowerShell\v1.0\powershell.exe".into()],
            ),
            proc_row_windows(
                200,
                100,
                r"C:\Program Files\nodejs\node.exe",
                &[
                    r"C:\Program Files\nodejs\node.exe".into(),
                    r"C:\Users\x\AppData\Roaming\npm/node_modules/@moonshot-ai/kimi-code/dist/main.mjs".into(),
                ],
            ),
        ];
        let hit = match_agent_in_subtree(100, &rows, &catalog()).unwrap();
        assert_eq!(hit.agent_id, "kimi-code");
        assert_eq!(hit.pid, 200);
    }

    #[test]
    fn package_dir_segment_uses_last_node_modules_for_pnpm_layout() {
        // pnpm 嵌套布局:包路径含两段 node_modules,身份段在**最后一个**
        // node_modules 之后;第一个之后是 ".pnpm" 不得误用。
        let rows = vec![
            proc_row_windows(100, 4, r"C:\pwsh\pwsh.exe", &[r"C:\pwsh\pwsh.exe".into()]),
            proc_row_windows(
                200,
                100,
                r"C:\node\node.exe",
                &[
                    r"C:\node\node.exe".into(),
                    r"C:\x\node_modules\.pnpm\@moonshot-ai+kimi-code@2.1.1\node_modules\@moonshot-ai\kimi-code\dist\main.mjs".into(),
                ],
            ),
        ];
        let hit = match_agent_in_subtree(100, &rows, &catalog()).unwrap();
        assert_eq!(hit.agent_id, "kimi-code");
    }

    #[test]
    fn package_dir_segment_matches_npm_package_stem() {
        // 包名 ≠ 命令名的通用覆盖:opencode 的 detect.command 是
        // "opencode",npm 包是 "opencode-ai" —— JS 形态(未来包布局变化
        // / 早期版本)进程为 node + 脚本时,包目录段 "opencode-ai" 经
        // install.methods 的 npm package 名归一到该条目。
        let rows = vec![
            proc_row_windows(100, 4, r"C:\pwsh\pwsh.exe", &[r"C:\pwsh\pwsh.exe".into()]),
            proc_row_windows(
                200,
                100,
                r"C:\node\node.exe",
                &[
                    r"C:\node\node.exe".into(),
                    r"C:\x\AppData\Roaming\npm\node_modules\opencode-ai\dist\index.js".into(),
                ],
            ),
        ];
        let hit = match_agent_in_subtree(100, &rows, &catalog()).unwrap();
        assert_eq!(hit.agent_id, "opencode");
    }

    #[test]
    fn package_dir_segment_requires_node_modules_anchor() {
        // 防误判守卫:`node C:\project\kimi\index.js` 只是跑一个同名目录
        // 下的脚本(没有 node_modules 锚),不是 kimi-code —— 与
        // `vim kimi` 同级的不变量。
        let rows = vec![
            proc_row_windows(100, 4, r"C:\pwsh\pwsh.exe", &[r"C:\pwsh\pwsh.exe".into()]),
            proc_row_windows(
                200,
                100,
                r"C:\node\node.exe",
                &[
                    r"C:\node\node.exe".into(),
                    r"C:\Users\x\project\kimi\index.js".into(),
                ],
            ),
        ];
        assert!(match_agent_in_subtree(100, &rows, &catalog()).is_none());
    }

    #[test]
    fn unix_node_form_matches_via_package_dir_segment() {
        // unix 同款盲区兜底:脚本路径 basename 是通用名(argv1 规则命不
        // 中)且 proctitle 未覆写时,node_modules 包目录段是通用身份信号。
        let rows = parse_ps_table(
            "  501     1 /sbin/launchd\n  8151   999 zsh\n  8152  8151 node /usr/local/lib/node_modules/@moonshot-ai/kimi-code/dist/main.mjs\n",
        );
        let hit = match_collaborative_agent(8152, &rows, &catalog()).unwrap();
        assert_eq!(hit.agent_id, "kimi-code");
        assert_eq!(hit.pid, 8152);
    }

    #[test]
    fn windows_foreground_does_not_match_plain_argument_named_like_cli() {
        // `notepad kimi`(普通参数,非脚本文件)不得命中 —— shim_tokens 只
        // 收 `.cmd`/`.bat`/`.ps1` 文件的 basename。
        let rows = vec![proc_row_windows(
            100,
            4,
            r"C:\WINDOWS\system32\notepad.exe",
            &[r"C:\WINDOWS\system32\notepad.exe".into(), "kimi".into()],
        )];
        assert!(match_agent_in_subtree(100, &rows, &catalog()).is_none());
    }

    #[test]
    fn subtree_direct_child_hit() {
        let rows = vec![
            proc_row_windows(
                100,
                4,
                r"C:\Program Files\PowerShell\7\pwsh.exe",
                &[r"C:\Program Files\PowerShell\7\pwsh.exe".into()],
            ),
            proc_row_windows(
                200,
                100,
                r"C:\opencode\OPENCODE.EXE",
                &[r"C:\opencode\OPENCODE.EXE".into()],
            ),
        ];
        let hit = match_agent_in_subtree(100, &rows, &catalog()).unwrap();
        assert_eq!(hit.agent_id, "opencode");
        assert_eq!(hit.pid, 200);
    }

    #[test]
    fn subtree_node_argv1_runtime_hit() {
        // node 运行时 + argv1 basename == command 的 argv1 规则(不依赖
        // `.cmd` shim)。npm 在 unix/部分 Windows 布局下会给 bin 建一个
        // 与命令同名的入口(`...\kimi\bin\kimi`),argv1 直接命中。
        let rows = vec![
            proc_row_windows(
                100,
                4,
                r"C:\Program Files\PowerShell\7\pwsh.exe",
                &[r"C:\Program Files\PowerShell\7\pwsh.exe".into()],
            ),
            proc_row_windows(
                220,
                100,
                r"C:\node\node.exe",
                &[
                    r"C:\node\node.exe".into(),
                    r"C:\Users\x\AppData\Roaming\npm\node_modules\kimi\bin\kimi".into(),
                ],
            ),
        ];
        let hit = match_agent_in_subtree(100, &rows, &catalog()).unwrap();
        assert_eq!(hit.agent_id, "kimi-code");
        assert_eq!(hit.pid, 220, "返回命中 agent 的 pid,不是子树根的");
    }

    #[test]
    fn subtree_notepad_kimi_arg_is_not_matched() {
        // `notepad.exe kimi` 同 `vim kimi` 回归:argv1 的 kimi 只是
        // 参数,argv0 notepad 非脚本运行时,不得误判白名单前台。
        let rows = vec![
            proc_row_windows(100, 4, r"C:\pwsh\pwsh.exe", &[r"C:\pwsh\pwsh.exe".into()]),
            proc_row_windows(
                230,
                100,
                r"C:\WINDOWS\notepad.exe",
                &["notepad.exe".into(), "kimi".into()],
            ),
        ];
        assert!(match_agent_in_subtree(100, &rows, &catalog()).is_none());
    }

    #[test]
    fn subtree_depth_is_capped_at_8() {
        // 链 100 → 101 → … → 109:深度 8(108)的 agent 命中,
        // 深度 9(109)的不得命中。
        let mut rows: Vec<ProcRow> = (100..=109_i32)
            .map(|pid| proc_row_windows(pid, pid - 1, "pwsh.exe", &["pwsh.exe".into()]))
            .collect();
        rows[9] = proc_row_windows(109, 108, "opencode.exe", &["opencode.exe".into()]);
        assert!(
            match_agent_in_subtree(100, &rows, &catalog()).is_none(),
            "深度 9 超上限不得命中"
        );
        rows[9] = proc_row_windows(109, 108, "pwsh.exe", &["pwsh.exe".into()]);
        rows[8] = proc_row_windows(108, 107, "opencode.exe", &["opencode.exe".into()]);
        let hit = match_agent_in_subtree(100, &rows, &catalog()).unwrap();
        assert_eq!(hit.pid, 108, "深度 8 在上限内,应命中");
    }

    #[test]
    fn subtree_unknown_root_and_empty_rows_miss() {
        let rows = vec![proc_row_windows(
            100,
            4,
            "opencode.exe",
            &["opencode.exe".into()],
        )];
        assert!(
            match_agent_in_subtree(999, &rows, &catalog()).is_none(),
            "root 不在快照中"
        );
        assert!(
            match_agent_in_subtree(100, &[], &catalog()).is_none(),
            "空快照"
        );
    }

    // ---- 改名覆盖层前台识别(2026-09-13)----

    #[test]
    fn alias_matches_via_script_argv1_and_direct_argv0() {
        // unix 形态一:npm 包装形态 argv0=node、argv1=…/myclaude(改名后
        // 的脚本路径 basename 是新名字,builtin 名命不中,override 名命中)。
        let rows = parse_ps_table(
            "  501     1 /sbin/launchd\n  8151   999 zsh\n  8152  8151 node /opt/homebrew/bin/myclaude\n",
        );
        let hit = match_collaborative_agent(8152, &rows, &catalog_with_claude_alias()).unwrap();
        assert_eq!(hit.agent_id, "claude-code");
        assert_eq!(hit.pid, 8152);
        // unix 形态二:直接执行改名后的二进制(argv0 命中 override 名)。
        let rows =
            parse_ps_table("  501     1 /sbin/launchd\n  8152   501 /usr/local/bin/myclaude\n");
        let hit = match_collaborative_agent(8152, &rows, &catalog_with_claude_alias()).unwrap();
        assert_eq!(hit.agent_id, "claude-code");
        // builtin 名仍然有效(并集语义:用户可能两份都留着)。
        let rows = parse_ps_table(PS_SAMPLE);
        let hit = match_collaborative_agent(8152, &rows, &catalog_with_claude_alias()).unwrap();
        assert_eq!(hit.agent_id, "claude-code");
    }

    #[test]
    fn alias_as_plain_argument_is_not_matched() {
        // `vim myclaude`(编辑器打开同名文件)不得误判 —— argv1 规则只在
        // argv0 是脚本运行时成立,override 名同样受这条不变量约束。
        let rows = parse_ps_table("  501     1 /sbin/launchd\n  9300   501 vim myclaude\n");
        assert!(match_collaborative_agent(9300, &rows, &catalog_with_claude_alias()).is_none());
        // `bash myclaude` 同理(argv0 非 node/deno/bun)。
        let rows = parse_ps_table("  501     1 /sbin/launchd\n  9400   501 bash myclaude\n");
        assert!(match_collaborative_agent(9400, &rows, &catalog_with_claude_alias()).is_none());
    }

    #[test]
    fn windows_subtree_matches_alias_exe_and_shim() {
        // Windows 形态一:改名后的 exe(MYCLAUDE.EXE → 归一化 "myclaude",
        // basename/小写/剥 .exe 对 override 名自动生效)。
        let rows = vec![
            proc_row_windows(100, 4, r"C:\pwsh\pwsh.exe", &[r"C:\pwsh\pwsh.exe".into()]),
            proc_row_windows(
                200,
                100,
                r"C:\Tools\MyClaude.EXE",
                &[r"C:\Tools\MyClaude.EXE".into()],
            ),
        ];
        let hit = match_agent_in_subtree(100, &rows, &catalog_with_claude_alias()).unwrap();
        assert_eq!(hit.agent_id, "claude-code");
        // Windows 形态二:npm `.cmd` shim 形态(cmd /c myclaude.cmd →
        // shim_tokens 命中;H3 规则对 override 名复用)。
        let rows = vec![
            proc_row_windows(100, 4, r"C:\pwsh\pwsh.exe", &[r"C:\pwsh\pwsh.exe".into()]),
            proc_row_windows(
                200,
                100,
                r"C:\WINDOWS\system32\cmd.exe",
                &[
                    r"C:\WINDOWS\system32\cmd.exe".into(),
                    "/c".into(),
                    r"C:\Users\x\AppData\Roaming\npm\myclaude.cmd".into(),
                ],
            ),
        ];
        let hit = match_agent_in_subtree(100, &rows, &catalog_with_claude_alias()).unwrap();
        assert_eq!(hit.agent_id, "claude-code");
        // 不误判:`notepad myclaude`(普通参数)不命中。
        let rows = vec![
            proc_row_windows(100, 4, r"C:\pwsh\pwsh.exe", &[r"C:\pwsh\pwsh.exe".into()]),
            proc_row_windows(
                230,
                100,
                r"C:\WINDOWS\notepad.exe",
                &["notepad.exe".into(), "myclaude".into()],
            ),
        ];
        assert!(match_agent_in_subtree(100, &rows, &catalog_with_claude_alias()).is_none());
    }

    /// unix 包装语义(2026-08-26):fd 无前台进程组(/dev/null 顶位)
    /// → foreground_agent None → NoAgent。
    #[cfg(unix)]
    #[test]
    fn foreground_agent_outcome_unix_wraps_no_agent() {
        let outcome = foreground_agent_outcome(&FgDetectFd::for_test(), &catalog());
        assert!(matches!(outcome, DetectOutcome::NoAgent), "{outcome:?}");
    }

    #[cfg(unix)]
    #[test]
    fn classify_unlinked_exec_path_handles_claude_update_and_blocks_agy_spoofing() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let agy_real = dir.path().join("real-agy");
        std::fs::write(
            &agy_real,
            "#!/bin/sh\nprintf '  --conversation   Resume by ID\\n  acp   Start the Agent Client Protocol (ACP) stdio server\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(&agy_real, std::fs::Permissions::from_mode(0o700)).unwrap();

        let mut catalog = catalog();
        catalog
            .agents
            .iter_mut()
            .find(|entry| entry.is_antigravity_cli())
            .unwrap()
            .detect
            .command = agy_real.to_str().unwrap().into();
        let entry = catalog
            .agents
            .iter()
            .find(|entry| entry.is_antigravity_cli())
            .unwrap();
        let lookup = AgyBinaryLookup::default();

        // 1) 普通已 unlink 的 claude -> claude.exe 链放行给 other_agent
        let claude_exe = dir.path().join("claude.exe");
        let claude_link = dir.path().join("claude");
        std::os::unix::fs::symlink(&claude_exe, &claude_link).unwrap();
        assert!(matches!(
            classify_unlinked_antigravity(&lookup, entry, &claude_link, true, || Some(true)),
            AntigravityInvocation::Other
        ));

        // 2) 悬空 symlink 指向已删除的 agy 必须 fail-closed
        let deleted_agy = dir.path().join("agy");
        let spoof_codex = dir.path().join("codex");
        std::os::unix::fs::symlink(&deleted_agy, &spoof_codex).unwrap();
        assert!(matches!(
            classify_unlinked_antigravity(&lookup, entry, &spoof_codex, true, || Some(true)),
            AntigravityInvocation::Unverified
        ));

        // 3) 原地替换更新后的真 agy 仍按 AGY 识别（Interactive / NonInteractive）
        let agy_symlink = dir.path().join("agy-symlink");
        std::os::unix::fs::symlink(&agy_real, &agy_symlink).unwrap();
        assert!(matches!(
            classify_unlinked_antigravity(&lookup, entry, &agy_symlink, true, || Some(true)),
            AntigravityInvocation::Interactive
        ));
        assert!(matches!(
            classify_unlinked_antigravity(&lookup, entry, &agy_symlink, true, || Some(false)),
            AntigravityInvocation::NonInteractive
        ));

        // 4) symlink 成环必须 fail-closed
        let loop_a = dir.path().join("loop-a");
        let loop_b = dir.path().join("loop-b");
        std::os::unix::fs::symlink(&loop_b, &loop_a).unwrap();
        std::os::unix::fs::symlink(&loop_a, &loop_b).unwrap();
        assert!(matches!(
            classify_unlinked_antigravity(&lookup, entry, &loop_a, true, || Some(true)),
            AntigravityInvocation::Unverified
        ));

        // 5) 相对路径必须 fail-closed
        assert!(matches!(
            classify_unlinked_antigravity(
                &lookup,
                entry,
                std::path::Path::new("./claude"),
                true,
                || Some(true),
            ),
            AntigravityInvocation::Unverified
        ));

        // 6) !candidate_from_args 时非 agy 名符号链接指向真 agy 仍须识别为 AGY
        let custom_name_to_agy = dir.path().join("mytool");
        std::os::unix::fs::symlink(&agy_real, &custom_name_to_agy).unwrap();
        assert!(matches!(
            classify_unlinked_antigravity(&lookup, entry, &custom_name_to_agy, false, || Some(
                true
            )),
            AntigravityInvocation::Interactive
        ));

        // 7) 超过 8 跳符号链接必须 fail-closed
        let mut hop_path = dir.path().join("hop-target");
        for i in 0..10 {
            let next = dir.path().join(format!("hop-{i}"));
            std::os::unix::fs::symlink(&hop_path, &next).unwrap();
            hop_path = next;
        }
        assert!(matches!(
            classify_unlinked_antigravity(&lookup, entry, &hop_path, true, || Some(true)),
            AntigravityInvocation::Unverified
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn unlinked_claude_process_stays_detected_in_watcher_and_terminal_list() {
        use std::io::{Read, Write};
        use std::process::{Command, Stdio};

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("keepalive.c");
        let v1 = dir.path().join("v1");
        let v2 = dir.path().join("v2");
        let exe = dir.path().join("claude.exe");
        let link = dir.path().join("claude");
        std::fs::write(
            &src,
            "#include <stdio.h>\n#include <unistd.h>\nint main(void) { write(1, \"R\", 1); return getchar() == EOF; }\n",
        )
        .unwrap();
        assert!(Command::new("cc")
            .arg(&src)
            .arg("-o")
            .arg(&v1)
            .status()
            .unwrap()
            .success());
        std::fs::copy(&v1, &v2).unwrap();
        std::fs::hard_link(&v1, &exe).unwrap();
        std::os::unix::fs::symlink(&exe, &link).unwrap();

        let mut child = Command::new(&link)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut ready = [0u8; 1];
        child.stdout.take().unwrap().read_exact(&mut ready).unwrap();
        let pid = child.id() as i32;
        let shell_pid = std::process::id() as i32;
        let shell_ppid = unsafe { libc::getppid() };

        // 模拟 npm 自动更新 unlink 旧二进制
        std::fs::remove_file(&exe).unwrap();
        std::fs::remove_file(&v1).unwrap();
        std::fs::hard_link(&v2, &exe).unwrap();

        let id = kaya_agent_observer::native::sample_process(pid as u32)
            .unwrap()
            .identity;
        assert_eq!(kaya_agent_observer::native::executable_path(id), None);

        let catalog = catalog();
        let mut rows = vec![
            ProcRow {
                pid: shell_pid,
                ppid: shell_ppid,
                tokens: vec!["zsh".into()],
                shim_tokens: Vec::new(),
                script_segments: Vec::new(),
                native_command: Some(NativeProcessCommand::Unix),
            },
            ProcRow {
                pid,
                ppid: shell_pid,
                tokens: vec!["claude".into()],
                shim_tokens: Vec::new(),
                script_segments: Vec::new(),
                native_command: Some(NativeProcessCommand::Unix),
            },
        ];
        rows.sort_by_key(|r| r.pid);

        assert_eq!(
            match_foreground_verbose_in_pty(false, Some(pid), &rows, &catalog, Some(shell_pid)),
            FgMatch::Agent(RunningAgent {
                agent_id: "claude-code".into(),
                pid,
            })
        );
        let listed = terminal_list_evidence(false, pid, shell_pid, &rows, &catalog);
        assert!(
            matches!(
                listed,
                Some((FgMatch::Agent(ref agent), _)) if agent.agent_id == "claude-code" && agent.pid == pid
            ),
            "expected claude-code in terminal_list_evidence, got {listed:?}"
        );

        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(b"\n");
        }
        let _ = child.wait();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn unlinked_agy_with_spoofed_codex_argv0_never_becomes_codex() {
        use std::io::{Read, Write};
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("keepalive.c");
        let agy_bin = dir.path().join("agy");
        std::fs::write(
            &src,
            "#include <stdio.h>\n#include <unistd.h>\nint main(void) { write(1, \"R\", 1); return getchar() == EOF; }\n",
        )
        .unwrap();
        assert!(Command::new("cc")
            .arg(&src)
            .arg("-o")
            .arg(&agy_bin)
            .status()
            .unwrap()
            .success());

        let mut child = Command::new(&agy_bin)
            .arg0("codex")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut ready = [0u8; 1];
        child.stdout.take().unwrap().read_exact(&mut ready).unwrap();
        let pid = child.id() as i32;
        let shell_pid = std::process::id() as i32;
        let shell_ppid = unsafe { libc::getppid() };

        std::fs::remove_file(&agy_bin).unwrap();

        let catalog = catalog();
        let rows = vec![
            ProcRow {
                pid: shell_pid,
                ppid: shell_ppid,
                tokens: vec!["zsh".into()],
                shim_tokens: Vec::new(),
                script_segments: Vec::new(),
                native_command: Some(NativeProcessCommand::Unix),
            },
            ProcRow {
                pid,
                ppid: shell_pid,
                tokens: vec!["codex".into()],
                shim_tokens: Vec::new(),
                script_segments: Vec::new(),
                native_command: Some(NativeProcessCommand::Unix),
            },
        ];

        assert_eq!(
            match_foreground_verbose_in_pty(false, Some(pid), &rows, &catalog, Some(shell_pid)),
            FgMatch::NoAgent
        );
        assert!(terminal_list_evidence(false, pid, shell_pid, &rows, &catalog).is_none());

        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(b"\n");
        }
        let _ = child.wait();
    }

    #[cfg(unix)]
    #[test]
    fn terminal_list_windows_evidence_includes_verified_interactive_agy_as_agent() {
        let catalog = load_catalog_from(None);
        let dir = tempfile::tempdir().unwrap();
        let agy_bin = dir.path().join("agy");
        std::fs::write(
            &agy_bin,
            "#!/bin/sh\nprintf '  --conversation   Resume by ID\\n  acp   Start the Agent Client Protocol (ACP) stdio server\\n'\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&agy_bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let mut custom = catalog;
        let exe = agy_bin.to_str().unwrap().to_string();
        custom
            .agents
            .iter_mut()
            .find(|entry| entry.is_antigravity_cli())
            .unwrap()
            .detect
            .command = exe.clone();
        let make_row = |pid, parent, path: &str, args: &[&str]| {
            let mut row = proc_row_windows(
                pid,
                parent,
                path,
                &args.iter().map(|s| (*s).to_string()).collect::<Vec<_>>(),
            );
            if let Some(NativeProcessCommand::Windows { started_at, .. }) = &mut row.native_command
            {
                *started_at = pid as u64;
            }
            row
        };
        let rows = vec![
            make_row(100, 1, "pwsh.exe", &["pwsh.exe"]),
            make_row(200, 100, &exe, &[&exe, "-c"]),
        ];
        let evidence = terminal_list_evidence(true, 100, 100, &rows, &custom);
        assert!(
            matches!(
                evidence,
                Some((FgMatch::Agent(ref agent), _)) if agent.agent_id == "antigravity-cli" && agent.pid == 200
            ),
            "verified interactive agy should appear as read-only Agent in terminal_list_evidence: {evidence:?}"
        );

        // 非交互式 `agy acp` 仍应返回 None
        let non_interactive = vec![
            make_row(100, 1, "pwsh.exe", &["pwsh.exe"]),
            make_row(201, 100, &exe, &[&exe, "acp"]),
        ];
        assert!(
            terminal_list_evidence(true, 100, 100, &non_interactive, &custom).is_none(),
            "non-interactive agy acp must remain omitted from terminal_list_evidence"
        );
    }

    #[test]
    fn proc_row_unix_preserves_paths_with_spaces_and_proctitle_padding() {
        let catalog = catalog();
        let rows = vec![
            proc_row_unix(
                100,
                1,
                &["/Users/Alice Smith/tools/codex".into(), "--profile".into()],
            ),
            proc_row_unix(
                101,
                1,
                &[
                    "node".into(),
                    "/Users/Alice Smith/.nvm/lib/node_modules/@openai/codex/bin/codex.js".into(),
                ],
            ),
            proc_row_unix(102, 1, &["kimi-code   ".into()]),
        ];
        assert_eq!(rows[0].tokens[0], "codex");
        assert_eq!(
            match_collaborative_agent(100, &rows, &catalog)
                .unwrap()
                .agent_id,
            "codex"
        );
        assert_eq!(
            match_collaborative_agent(101, &rows, &catalog)
                .unwrap()
                .agent_id,
            "codex"
        );
        assert_eq!(
            match_collaborative_agent(102, &rows, &catalog)
                .unwrap()
                .agent_id,
            "kimi-code"
        );
    }

    #[test]
    fn unix_ps_table_matches_npm_exe_binaries_without_matching_editor_args() {
        let catalog = catalog();
        let rows = parse_ps_table(
            "  501     1 /sbin/launchd\n\
             \x20 8151   501 /bin/zsh\n\
             \x20 8201  8151 /Users/x/.nvm/versions/node/v22/lib/node_modules/@anthropic-ai/claude-code/bin/claude.exe --resume\n\
             \x20 8202  8151 /Users/x/.nvm/versions/node/v22/lib/node_modules/opencode-ai/bin/opencode.exe\n\
             \x20 8203  8151 /usr/bin/vim /tmp/claude.exe\n\
             \x20 8204  8151 /tmp/.exe\n",
        );
        let claude = match_collaborative_agent(8201, &rows, &catalog).unwrap();
        assert_eq!(claude.agent_id, "claude-code");
        assert_eq!(claude.pid, 8201);

        let opencode = match_collaborative_agent(8202, &rows, &catalog).unwrap();
        assert_eq!(opencode.agent_id, "opencode");
        assert_eq!(opencode.pid, 8202);

        assert!(match_collaborative_agent(8203, &rows, &catalog).is_none());
        assert!(match_collaborative_agent(8204, &rows, &catalog).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn terminal_list_evidence_prioritizes_interactive_agy_over_collaborative_agents() {
        use crate::agents::catalog::ANTIGRAVITY_CLI_ID;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let agy_bin = dir.path().join("agy.exe");
        std::fs::write(
            &agy_bin,
            "#!/bin/sh\nprintf '  --conversation   Resume by ID\\n  acp   Start the Agent Client Protocol (ACP) stdio server\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(&agy_bin, std::fs::Permissions::from_mode(0o700)).unwrap();

        let mut custom = catalog();
        let exe = agy_bin.to_str().unwrap().to_string();
        custom
            .agents
            .iter_mut()
            .find(|entry| entry.is_antigravity_cli())
            .unwrap()
            .detect
            .command = exe.clone();

        let make_row = |pid, parent, path: &str, args: &[&str]| {
            let mut row = proc_row_windows(
                pid,
                parent,
                path,
                &args.iter().map(|s| (*s).to_string()).collect::<Vec<_>>(),
            );
            if let Some(NativeProcessCommand::Windows { started_at, .. }) = &mut row.native_command
            {
                *started_at = pid as u64;
            }
            row
        };

        let subtree_rows = vec![
            make_row(100, 1, "pwsh.exe", &["pwsh.exe"]),
            make_row(101, 100, "codex.exe", &["codex.exe"]),
            make_row(102, 101, &exe, &[&exe, "-c"]),
        ];
        let subtree_evidence = terminal_list_evidence(true, 100, 100, &subtree_rows, &custom);
        assert!(
            matches!(
                subtree_evidence,
                Some((FgMatch::Agent(ref agent), _)) if agent.agent_id == ANTIGRAVITY_CLI_ID && agent.pid == 102
            ),
            "subtree terminal_list_evidence must prefer AGY over collaborative agents: {subtree_evidence:?}"
        );

        let chain_rows = vec![
            make_row(100, 1, "pwsh.exe", &["pwsh.exe"]),
            make_row(102, 100, &exe, &[&exe, "-c"]),
            make_row(103, 102, "claude.exe", &["claude.exe"]),
        ];
        let chain_evidence = terminal_list_evidence(false, 103, 100, &chain_rows, &custom);
        assert!(
            matches!(
                chain_evidence,
                Some((FgMatch::Agent(ref agent), _)) if agent.agent_id == ANTIGRAVITY_CLI_ID && agent.pid == 102
            ),
            "ancestor chain terminal_list_evidence must prefer AGY over collaborative child: {chain_evidence:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn terminal_list_probe_does_not_short_circuit_on_unstarted_nodes_before_detecting_agy() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let agy_bin = dir.path().join("agy");
        std::fs::write(
            &agy_bin,
            "#!/bin/sh\nprintf '  --conversation   Resume by ID\\n  acp   Start the Agent Client Protocol (ACP) stdio server\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(&agy_bin, std::fs::Permissions::from_mode(0o700)).unwrap();

        let mut custom = catalog();
        let exe = agy_bin.to_str().unwrap().to_string();
        custom
            .agents
            .iter_mut()
            .find(|entry| entry.is_antigravity_cli())
            .unwrap()
            .detect
            .command = exe.clone();

        // 1) Unix 祖先链：depth 0 子进程 started == 0（不可读启动时间/跨 UID 子进程），
        // 其父进程为交互式或未核验 agy，必须继续向上遍历并检出 AntigravityExcluded。
        let self_pid = std::process::id() as i32;
        let dead_fg_pid = 999_991;
        let mut agy_parent_interactive = proc_row_unix(self_pid, 100, &[exe.clone(), "-c".into()]);
        agy_parent_interactive.pid = self_pid;
        agy_parent_interactive.ppid = 100;
        let unix_chain = vec![
            proc_row_unix(100, 1, &["zsh".into()]),
            agy_parent_interactive,
            ProcRow {
                pid: dead_fg_pid,
                ppid: self_pid,
                tokens: Vec::new(),
                shim_tokens: Vec::new(),
                script_segments: Vec::new(),
                native_command: None,
            },
        ];
        assert_eq!(
            terminal_list_probe(false, dead_fg_pid, 100, &unix_chain, &custom),
            TerminalListProbe::AntigravityExcluded
        );
        assert!(terminal_list_evidence(false, dead_fg_pid, 100, &unix_chain, &custom).is_none());

        let unix_chain_unverified = vec![
            proc_row_unix(100, 1, &["zsh".into()]),
            proc_row_unix(200, 100, &["/tmp/fake/agy".into()]),
            proc_row_unix(dead_fg_pid, 200, &["child".into()]),
        ];
        assert_eq!(
            terminal_list_probe(false, dead_fg_pid, 100, &unix_chain_unverified, &custom),
            TerminalListProbe::AntigravityExcluded
        );

        // 2) Windows 子树：存在 started_at == 0 的 shell 或兄弟子进程时，仍须遍历子树检出 AGY。
        let make_win_row = |pid: i32, parent: i32, path: &str, args: &[&str], started: u64| {
            let mut row = proc_row_windows(
                pid,
                parent,
                path,
                &args.iter().map(|s| (*s).to_string()).collect::<Vec<_>>(),
            );
            if let Some(NativeProcessCommand::Windows { started_at, .. }) = &mut row.native_command
            {
                *started_at = started;
            }
            row
        };
        let win_sibling_zero_started = vec![
            make_win_row(100, 1, "pwsh.exe", &["pwsh.exe"], 100),
            make_win_row(101, 100, "helper.exe", &["helper.exe"], 0),
            make_win_row(102, 100, &exe, &[&exe, "-c"], 102),
        ];
        assert_eq!(
            terminal_list_probe(true, 100, 100, &win_sibling_zero_started, &custom),
            TerminalListProbe::AntigravityExcluded
        );
        assert!(
            terminal_list_evidence(true, 100, 100, &win_sibling_zero_started, &custom).is_none()
        );

        let win_shell_zero_started_unverified = vec![
            make_win_row(100, 1, "pwsh.exe", &["pwsh.exe"], 0),
            make_win_row(101, 100, "helper.exe", &["helper.exe"], 0),
            make_win_row(102, 100, "agy.exe", &["agy.exe"], 102),
        ];
        assert_eq!(
            terminal_list_probe(true, 100, 100, &win_shell_zero_started_unverified, &custom),
            TerminalListProbe::AntigravityExcluded
        );

        // 3) 对照：无 AGY 且存在 started == 0 节点仍返回 Unavailable。
        let plain_incomplete = vec![
            make_win_row(100, 1, "pwsh.exe", &["pwsh.exe"], 100),
            make_win_row(101, 100, "helper.exe", &["helper.exe"], 0),
        ];
        assert_eq!(
            terminal_list_probe(true, 100, 100, &plain_incomplete, &custom),
            TerminalListProbe::Unavailable
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn unix_foreground_and_terminal_list_match_binary_under_path_with_spaces() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Command, Stdio};

        let dir = tempfile::tempdir().unwrap();
        let spaced_dir = dir.path().join("dir with spaces");
        std::fs::create_dir_all(&spaced_dir).unwrap();
        let src = dir.path().join("codex.c");
        let codex_bin = spaced_dir.join("codex");
        std::fs::write(
            &src,
            "#include <stdio.h>\nint main(void) { puts(\"READY\"); fflush(stdout); return getchar() == EOF; }\n",
        )
        .unwrap();
        assert!(Command::new("cc")
            .arg(&src)
            .arg("-o")
            .arg(&codex_bin)
            .status()
            .unwrap()
            .success());
        std::fs::set_permissions(&codex_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut child = Command::new(&codex_bin)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready.trim(), "READY");

        let pid = child.id() as i32;
        let shell_pid = std::process::id() as i32;
        let shell_ppid = unsafe { libc::getppid() };
        let mut rows = parse_ps_table(&format!(
            "{shell_pid} {shell_ppid} /bin/zsh\n{pid} {shell_pid} {}\n",
            codex_bin.display()
        ));
        for row in &mut rows {
            row.native_command = Some(NativeProcessCommand::Unix);
        }

        let catalog = catalog();
        assert_eq!(
            match_foreground_verbose_in_pty(false, Some(pid), &rows, &catalog, Some(shell_pid)),
            FgMatch::Agent(RunningAgent {
                agent_id: "codex".into(),
                pid,
            })
        );
        let evidence = terminal_list_evidence(false, pid, shell_pid, &rows, &catalog);
        assert!(
            matches!(
                evidence,
                Some((FgMatch::Agent(ref agent), _)) if agent.agent_id == "codex" && agent.pid == pid
            ),
            "expected codex under spaced path in terminal_list_evidence, got {evidence:?}"
        );

        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(b"\n");
        }
        let _ = child.wait();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn dead_foreground_leader_still_detects_surviving_agent_member() {
        use portable_pty::{native_pty_system, CommandBuilder, PtySize};
        use std::io::{Read, Write};
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        use std::sync::{atomic::AtomicBool, Arc};

        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let src = dir.path().join("codex.c");
        let codex_bin = dir.path().join("codex");
        std::fs::write(
            &src,
            "#include <unistd.h>\nint main(void) { write(2, \"READY\\n\", 6); return pause(); }\n",
        )
        .unwrap();
        assert!(Command::new("cc")
            .arg(&src)
            .arg("-o")
            .arg(&codex_bin)
            .status()
            .unwrap()
            .success());
        std::fs::set_permissions(&codex_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let pair = native_pty_system().openpty(PtySize::default()).unwrap();
        let mut command = CommandBuilder::new("/bin/zsh");
        command.arg("-f");
        command.env("HOME", home.path());
        command.env("TERM", "xterm-256color");
        command.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
        command.cwd(home.path());
        let mut child = {
            let _lock = crate::pty::SHELL_SPAWN_LOCK.lock();
            pair.slave.spawn_command(command).unwrap()
        };
        drop(pair.slave);
        let shell_pid = child.process_id().unwrap();
        let fd = crate::pty::writer_store::dup_master_fd_for_shell(&*pair.master, Some(shell_pid))
            .unwrap();
        let mut writer = pair.master.take_writer().unwrap();
        let mut reader = pair.master.try_clone_reader().unwrap();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });

        let line = format!("/usr/bin/true | {}\r", codex_bin.display());
        writer.write_all(line.as_bytes()).unwrap();
        writer.flush().unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let (raw_pgid, identity) = loop {
            let pgid = nix::unistd::tcgetpgrp(fd.as_fd())
                .map(|p| p.as_raw())
                .unwrap_or(-1);
            let leader_gone = pgid > 0
                && pgid != shell_pid as i32
                && unsafe { libc::kill(pgid, 0) } != 0
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
            if leader_gone {
                if let Some(id) = crate::agents::instance::foreground_instance_for_fd(&fd) {
                    if id.pid != pgid && id.started_at != 0 {
                        break (pgid, id);
                    }
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for dead foreground leader pipeline (pgid={pgid}, shell={shell_pid})"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        };

        let catalog = catalog();
        assert_eq!(
            foreground_agent(&fd, &catalog),
            Some(RunningAgent {
                agent_id: "codex".into(),
                pid: identity.pid,
            })
        );

        let writers = crate::pty::writer_store::TerminalWriterStore::new();
        writers.insert(
            "dead-leader-tab".into(),
            crate::pty::writer_store::WriterEntry {
                writer: Arc::new(parking_lot::Mutex::new(writer)),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: crate::pty::writer_store::dup_master_fd_for_shell(
                    &*pair.master,
                    Some(shell_pid),
                )
                .unwrap(),
                domain: crate::pty::pane_writer::PaneWriteDomain::new(),
            },
        );
        assert_eq!(
            crate::llm::driving_roster::foreground_pgids(&writers, &["dead-leader-tab".into()]),
            vec![Some(identity.pid)]
        );

        unsafe {
            libc::kill(-raw_pgid, libc::SIGKILL);
        }
        writers.remove("dead-leader-tab");
        let _ = child.kill();
        drop(fd);
        drop(pair.master);
        let _ = child.wait();
    }

    #[test]
    fn parse_ps_table_and_proc_row_unix_handle_multibyte_utf8_tokens_without_panicking() {
        let ps_out = "101 1 /usr/bin/a实b --flag 真实测试\n\
                      102 1 /tmp/abc实def /tmp/测试/真实施.exe .exe /opt/bin/codex.EXE\n";
        let rows = parse_ps_table(ps_out);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].tokens, vec!["a实b", "--flag", "真实测试"]);
        assert_eq!(rows[1].tokens, vec!["abc实def", "真实施", ".exe", "codex"]);

        let args = vec![
            "/tmp/spaced dir/claude".to_string(),
            "a实b".to_string(),
            "/tmp/测试/真实施.exe".to_string(),
            ".exe".to_string(),
        ];
        let row = proc_row_unix(201, 1, &args);
        assert_eq!(row.tokens, vec!["claude", "a实b", "真实施", ".exe"]);
    }
}
