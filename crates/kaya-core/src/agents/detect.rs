//! PATH 探测与 `--version` 捕获。不引入 `which` crate —— 手写 PATH 遍历
//! 逻辑 20 行，且纯函数版本可直接单测。
//! 搜索 PATH 走 `augmented_path()`（登录 shell 快照 + 进程 PATH +
//! well-known 目录 + Windows 注册表现读 + Windows npm 动态 prefix），
//! 见下方「搜索 PATH 补全」一节的事故背景。

use super::catalog::AgentEntry;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

// 2026-09-09:2s → 5s。node 包装 CLI 的 `--version` 冷启动实测
// 1.3s+(kimi 0.41.0),机器繁忙时顶穿 2s → detect 显示「版本未知」
// (live 套件 detect_finds_all_four_clis_with_semver 抓到的真机 flake)。
// 超时只影响真挂住的 CLI:正常 CLI 退出即返回,detect_all_parallel
// 又是并发,面板首开耗时不因此变长。
const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
const AGY_HELP_BYTES: u64 = 64 * 1024;
/// `npm prefix -g` 捕获超时(W3.4):npm 冷启动在 Windows 上可达 1~2s,
/// 给 3s;超时静默 None,不拖死面板刷新链路。
pub const NPM_PREFIX_TIMEOUT: Duration = Duration::from_secs(3);
pub const MANAGED_CODEX_PROGRAM: &str = "package/vendor/aarch64-apple-darwin/bin/codex";

#[derive(Debug, Clone, PartialEq)]
pub struct DetectResult {
    pub installed: bool,
    pub version: Option<String>,
}

/// 在 PATH 字符串里找可执行文件。平台分派(cfg 薄壳);判定逻辑在
/// 两个显式参数的纯函数里,macOS host 可测 Windows 语义。
///
/// Windows 语义(W3.1,2026-08-25,解除首版 fail-closed 降级):
/// `;` 拆分(`:` 会把盘符拆碎)+ 剥引号段 + PATHEXT 候选。
/// 只命中带可执行扩展名的文件 —— 裸 `npm`(POSIX shell 脚本,与
/// npm.cmd 同目录)在 Windows 不可 CreateProcess,命中它会让后续
/// spawn 报 os error,比「未找到」更难诊断。
pub fn find_on_path_in(command: &str, path_env: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let pathext = parse_pathext(&std::env::var("PATHEXT").unwrap_or_default());
        find_on_path_in_windows(command, path_env, &pathext)
    }
    #[cfg(not(windows))]
    {
        find_on_path_in_unix(command, path_env)
    }
}

/// PATHEXT 解析(纯函数):小写、补前导点、丢空段;raw 为空给默认
/// [".exe", ".cmd", ".bat"](`.ps1` 不可直接 CreateProcess,不收)。
pub fn parse_pathext(raw: &str) -> Vec<String> {
    let exts: Vec<String> = raw
        .split(';')
        .filter_map(|s| {
            let s = s.trim().to_ascii_lowercase();
            if s.is_empty() {
                None
            } else if s.starts_with('.') {
                Some(s)
            } else {
                Some(format!(".{s}"))
            }
        })
        .collect();
    if exts.is_empty() {
        return vec![".exe".into(), ".cmd".into(), ".bat".into()];
    }
    exts
}

/// Windows 形态(纯函数):`;` 拆分 + 剥引号 + PATHEXT 候选。
// 仅 cfg(windows) 分支与测试引用 —— 非 Windows 非 test 构建下
// 是 dead code,allow 掉(host 可测性优先于警告洁癖)。
#[cfg_attr(not(windows), allow(dead_code))]
fn find_on_path_in_windows(command: &str, path_env: &str, pathext: &[String]) -> Option<PathBuf> {
    let lower = command.to_ascii_lowercase();
    let has_ext = pathext.iter().any(|e| lower.ends_with(e.as_str()));
    for dir in path_env.split(';') {
        let dir = dir.trim_matches('"');
        if dir.is_empty() {
            continue;
        }
        let base = Path::new(dir);
        if has_ext {
            let c = base.join(command);
            if c.is_file() {
                return Some(c);
            }
        } else {
            for ext in pathext {
                let c = base.join(format!("{command}{ext}"));
                if c.is_file() {
                    return Some(c);
                }
            }
        }
    }
    None
}

/// 官方 npm 启动脚本优先查找嵌套的平台包，再查找提升到同级的包。
/// 版本探测、Agent 管理和 App Server 必须检查同一份平台程序。
pub(crate) fn codex_npm_native(launcher: &Path) -> Option<PathBuf> {
    if !launcher.ends_with("@openai/codex/bin/codex.js") {
        return None;
    }
    let package = launcher.parent()?.parent()?;
    let nested = package.join("node_modules/@openai/codex-darwin-arm64");
    let hoisted = package.with_file_name("codex-darwin-arm64");
    let platform = [nested.as_path(), hoisted.as_path()]
        .into_iter()
        .find(|candidate| candidate.join("package.json").is_file())
        .unwrap_or(package);
    Some(platform.join("vendor/aarch64-apple-darwin/bin/codex"))
}

/// 用户 PATH 或自定义别名也可能经软链接回到整个可写的 Kaya 数据根。
/// 探测和子进程启动都做检查，避免把该目录中的程序交给未隔离的宿主。
pub fn outside_chat_data(path: &Path) -> bool {
    if !super::SYSTEM_CODEX_PLATFORM {
        return true;
    }
    let Some(data) = crate::data_root::kaya_root() else {
        return false;
    };
    if path.starts_with(&data) {
        return false;
    }
    let Ok(real) = path.canonicalize() else {
        return false;
    };
    match data.canonicalize() {
        Ok(root) => {
            if real.starts_with(&root) {
                return false;
            }
            if let Some(native) = codex_npm_native(&real) {
                // 平台包、本机程序都可能独立经链接回指 Chat。程序缺失交由兼容性诊断处理。
                return native
                    .ancestors()
                    .take(5)
                    .all(|part| match part.canonicalize() {
                        Ok(resolved) => !resolved.starts_with(&root),
                        Err(err) => err.kind() == std::io::ErrorKind::NotFound,
                    });
            }
            true
        }
        Err(err) => err.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Unix 形态(纯函数):`:` 拆分 + 执行位。原 `find_on_path_in` 逻辑改名。
fn find_on_path_in_unix(command: &str, path_env: &str) -> Option<PathBuf> {
    first_unix_executable(command, path_env).filter(|candidate| outside_chat_data(candidate))
}

fn first_unix_executable(command: &str, path_env: &str) -> Option<PathBuf> {
    path_env
        .split(':')
        .filter(|dir| !dir.is_empty())
        .map(|dir| Path::new(dir).join(command))
        .find(|p| is_executable(p))
}

#[cfg(unix)]
fn codex_command_blocked_in(command: &str, path: &str) -> bool {
    super::SYSTEM_CODEX_PLATFORM
        && first_unix_executable(command, path)
            .is_some_and(|candidate| !outside_chat_data(&candidate))
}

#[cfg(not(unix))]
fn codex_command_blocked_in(_command: &str, _path: &str) -> bool {
    false
}

/// 首个命中被拦截时，即使在后续目录安装，终端也不会启动新副本。
pub fn codex_path_blocked(entry: &AgentEntry, path: &str) -> bool {
    super::SYSTEM_CODEX_PLATFORM
        && entry.id == "codex"
        && launch_command_token(&entry.effective_launch_command())
            .is_some_and(|command| codex_command_blocked_in(command, path))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexBinaryResolution {
    Found(PathBuf),
    Missing,
    Blocked,
}

/// 统一解析系统 Codex 启动入口：优先运行时 PATH，查不到时回退到与 Agent 管理相同的扩展搜索 PATH。
/// 任一层级首个命中位于 Chat 可写数据目录内时均 fail-closed 返回 `Blocked`。
pub fn resolve_codex_launch_binary_in(
    entry: &AgentEntry,
    runtime_path: &str,
    search_path: &str,
) -> CodexBinaryResolution {
    if codex_path_blocked(entry, runtime_path) {
        return CodexBinaryResolution::Blocked;
    }
    if let Some(bin) = find_agent_launch_binary(entry, runtime_path) {
        return CodexBinaryResolution::Found(bin);
    }
    if codex_path_blocked(entry, search_path) {
        return CodexBinaryResolution::Blocked;
    }
    match find_agent_launch_binary(entry, search_path) {
        Some(bin) => CodexBinaryResolution::Found(bin),
        None => CodexBinaryResolution::Missing,
    }
}

pub fn resolve_codex_launch_binary(entry: &AgentEntry) -> CodexBinaryResolution {
    resolve_codex_launch_binary_in(entry, &runtime_path(), &augmented_path())
}

#[cfg(unix)]
pub(crate) fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// Windows 变体(移植首版,2026-08-24):Windows 没有 unix mode bits,
/// 文件存在即可执行 —— 与 `pty::env::find_executable_on_path_in` 的
/// 「只判 `is_file`」处理保持一致。
#[cfg(not(unix))]
pub(crate) fn is_executable(p: &Path) -> bool {
    p.is_file()
}

pub fn find_on_path(command: &str) -> Option<PathBuf> {
    find_on_path_in(command, &augmented_path())
}

/// 找与某个 bin 同目录的兄弟命令(如 claude 旁边的 npm)。
/// 用于「谁管理这个安装」的判定:npm 全局安装的 CLI,其 npm 一定在
/// 同一 bin 目录;script/brew 安装的则通常没有或不归它管。
/// Windows 认 .cmd/.exe shim(W3.2)。
pub fn sibling_command(bin: &Path, command: &str) -> Option<PathBuf> {
    sibling_command_flavor(cfg!(windows), bin, command)
}

/// 纯函数核心(macOS host 可测 Windows 分支)。Unix 分支保持
/// `is_executable`(执行位)语义,Windows 分支 `is_file`(无执行位概念,
/// 与 detect.rs 的 `is_executable` cfg 变体同口径)——不要图省事统一
/// 成 is_file,那会在 macOS 上把无执行位的同名文件误判为兄弟命令。
fn sibling_command_flavor(windows: bool, bin: &Path, command: &str) -> Option<PathBuf> {
    let dir = bin.parent()?;
    let candidates: Vec<String> = if windows {
        vec![
            format!("{command}.cmd"),
            format!("{command}.exe"),
            format!("{command}.bat"),
            command.to_string(),
        ]
    } else {
        vec![command.to_string()]
    };
    candidates.iter().map(|c| dir.join(c)).find(|p| {
        if windows {
            p.is_file()
        } else {
            is_executable(p) && outside_chat_data(p)
        }
    })
}

/// 判断某个 npm(bin 路径)的全局目录里是否装着 `package`。
/// 布局(原注释保留):Unix `<prefix>/bin/npm` → `<prefix>/lib/node_modules/<package>`;
/// Windows(W3.2):`<prefix>/npm.cmd` → `<prefix>/node_modules/<package>`
/// (npm.cmd 就在 prefix 根,无 bin/ 与 lib/ 两层)。
/// scoped 包(@scope/name)天然由 join 的两段路径覆盖。
/// 2026-08-21:update 前必查 —— 否则对 script/brew 装的 agent 跑
/// `npm install -g` 会装出第二份副本,detect 到的还是旧版。
pub fn npm_owns_package(npm_bin: &Path, package: &str) -> bool {
    npm_owns_package_flavor(cfg!(windows), npm_bin, package)
}

/// 纯函数核心(macOS host 可测 Windows 分支)。
fn npm_owns_package_flavor(windows: bool, npm_bin: &Path, package: &str) -> bool {
    let modules = if windows {
        npm_bin
            .parent()
            .map(|prefix| prefix.join("node_modules").join(package))
    } else {
        npm_bin
            .parent()
            .and_then(Path::parent)
            .map(|prefix| prefix.join("lib").join("node_modules").join(package))
    };
    modules.is_some_and(|d| d.is_dir())
}

/// 判断某个 brew 是否真的装着某个 cask / formula。cask 在
/// `<prefix>/Caskroom/<name>`、formula 在 `<prefix>/Cellar/<name>`。
/// 2026-08-21:update 前必查 —— 手动 dmg 安装的 GUI 应用(app_bundle
/// 探测判「已安装」)在 brew 里是 Not installed,`brew upgrade --cask`
/// 会报 "Cask 'x' is not installed" 白跑一趟。与
/// npm_owns_package 同源的归属语义。
///
/// prefix 候选取「裸路径推导」与「canonicalize 解析后推导」两个,任一
/// 命中即归属(2026-08-21 二次事故:只 canonicalize 会破坏 Intel 版
/// Homebrew —— /usr/local/bin/brew → ../Homebrew/bin/brew,解析后
/// prefix 变 /usr/local/Homebrew,Caskroom 却在 /usr/local/Caskroom;
/// 反之自定义软链 ~/.local/bin/brew → 标准布局又必须靠解析才找得到。
/// 两个候选都要查)。
pub fn brew_owns_package(brew_bin: &Path, name: &str, cask: bool) -> bool {
    brew_package_dirs(brew_bin, name, cask).any(|dir| dir.is_dir())
}

pub(super) fn brew_package_dirs(
    brew_bin: &Path,
    name: &str,
    cask: bool,
) -> impl Iterator<Item = PathBuf> {
    if name.is_empty() {
        return Vec::new().into_iter();
    }
    let store = if cask { "Caskroom" } else { "Cellar" };
    let mut candidates = vec![brew_bin.to_path_buf()];
    if let Ok(resolved) = std::fs::canonicalize(brew_bin) {
        candidates.push(resolved);
    }
    candidates
        .into_iter()
        .filter_map(|bin| {
            bin.parent()
                .and_then(Path::parent)
                .map(|prefix| prefix.join(store).join(name))
        })
        .collect::<Vec<_>>()
        .into_iter()
}

// ─── 搜索 PATH 补全(2026-08-20)─────────────────────────────────────────
//
// 事故背景:macOS 上从 Finder/Dock 启动的 GUI app 拿到的是 launchd 默认
// PATH(/usr/bin:/bin:/usr/sbin:/sbin),看不到 homebrew(/opt/homebrew/bin、
// /usr/local/bin)、nvm(~/.nvm/versions/node/<ver>/bin)、各 agent 自己的
// 安装目录(~/.kimi-code/bin 等)——用户明明装了 claude/kimi/opencode,
// Agents 管理中心却全部显示「未安装」,连 npm/brew 都探测不到(只剩
// /usr/bin/curl)。
//
// 修复:检测/安装用的搜索 PATH 由三段合成(去重、保序):
//   1. 登录 shell 捕获的 PATH —— 复用 round-70/127 已有基建
//      `pty::env::inherited_env()`(boot 时 `zsh -l -c 'printenv -0'`
//      快照,含 nvm/brew 初始化后的真实 PATH),最准确,优先;
//   2. 进程自身 PATH —— kaya-cli 或从终端启动 app 时它本来就是全的;
//   3. well-known 安装目录(只追加磁盘上存在的)—— boot 捕获失败
//      (rc 挂起超时等)时的兜底。
//
// 注意:这只是「搜索/执行」用的 PATH,不触碰 LLM run_shell 的
// `zsh -f -c` 反 alias 设计;run_shell 那边 round-70 已用 env_snapshot
// 解决同一问题,两条路径互不依赖。

/// 合成后的搜索 PATH。供 find_on_path / command_available 以及
/// 子进程(npm/brew/script 安装、`--version` 探测)的 env 注入使用。
pub fn augmented_path() -> String {
    let login_path = crate::pty::env::inherited_env().and_then(|env| env.get("PATH").cloned());
    let process_path = std::env::var("PATH").unwrap_or_default();
    // home 走单点 get_home_dir(Windows 移植 Phase 1a)。
    let home = crate::pty::env::get_home_dir().unwrap_or_default();
    // W1.2(2026-08-25):Windows 注册表现读 PATH 优先于 boot 冻结快照,
    // 长驻期间新装工具对 detect / install 立即可见。
    #[cfg(windows)]
    let login_path = crate::pty::env::windows_registry_path().or(login_path);
    // W3.1:搜索 PATH 的分隔符必须匹配平台(它会注入子进程 PATH env)。
    let sep = if cfg!(windows) { ';' } else { ':' };
    // W3.1:Windows well-known 候选(npm 全局 bin、Node 安装目录)。
    // %ProgramFiles% 读进程 env;读不到则不追加(注册表 PATH 通常已含)。
    #[cfg(windows)]
    let extra: Vec<PathBuf> = {
        let mut v = Vec::new();
        if let Ok(pf) = std::env::var("ProgramFiles") {
            v.push(Path::new(&pf).join("nodejs"));
        }
        if let Some(dir) = std::env::var_os("LOCALAPPDATA").filter(|dir| !dir.is_empty()) {
            v.push(PathBuf::from(dir).join("agy").join("bin"));
        }
        // W3.4(2026-08-28):npm 实际全局 prefix 动态发现 —— prefix 被
        // 改到注册表 PATH 之外时,装完的 agent 也要能 detect 到。
        // 进程级缓存,拿不到静默跳过。
        if let Some(prefix) = npm_global_prefix() {
            v.push(prefix);
        }
        v
    };
    #[cfg(not(windows))]
    let extra: Vec<PathBuf> = Vec::new();
    let search = augmented_path_with(login_path.as_deref(), &process_path, &home, &extra, sep);
    let search = if super::SYSTEM_CODEX_PLATFORM {
        // --version 和包管理器还会通过 PATH 解析解释器。
        search
            .split(':')
            .filter(|dir| {
                let dir = Path::new(dir);
                dir.is_absolute() && outside_chat_data(dir)
            })
            .collect::<Vec<_>>()
            .join(":")
    } else {
        search
    };
    append_managed_codex_path(&search)
}

/// 运行时 PATH —— 新 kaya tab / 登录环境实际会用的 PATH(Agents 面板的
/// 「运行时可见性」判定用它)。与 `augmented_path` 的**搜索**路径刻意区分:
/// 搜索路径额外带 well-known 与全部 nvm 版本 bin(「装没装优先」),因此
/// 用户终端解析不到的副本也会被 detect 到 —— 面板据此提示分叉并给修复入口。
///
/// macOS/Linux:boot 登录快照 PATH(与用户 PTY 同源);Windows:与用户 PTY
/// 共用 `windows_child_path` 单点(快照 + 注册表现读 + npm 动态 prefix)。
/// 快照缺失 / 空串回退进程 PATH。
pub fn runtime_path() -> String {
    let snapshot = crate::pty::env::inherited_env().and_then(|env| env.get("PATH").cloned());
    if let Some(p) = windows_child_path(snapshot.as_deref()) {
        return p;
    }
    append_managed_codex_path(&runtime_path_from(
        snapshot.as_deref(),
        &std::env::var("PATH").unwrap_or_default(),
    ))
}

/// 官方发行包在用户目录安装一份，追加到 Kaya 新终端与 Chat 共用的 PATH。
pub fn managed_codex_bin_dir() -> Option<PathBuf> {
    super::SYSTEM_CODEX_PLATFORM
        .then(crate::pty::env::get_home_dir)
        .flatten()
        .and_then(|home| {
            let root = super::agent_host_root(&home).join("agent-runtimes/codex");
            let bin = root.join("bin");
            super::check_agent_host_path(&home, &bin).ok()?;
            super::check_agent_host_path(&home, &root.join("versions")).ok()?;
            Some(bin)
        })
}

pub fn managed_codex_owns(binary: Option<&Path>) -> bool {
    managed_codex_bin_dir()
        .and_then(|bin| bin.parent().map(Path::to_owned))
        .is_some_and(|root| managed_codex_owns_in(&root, binary))
}

/// 托管安装的归属以发布的入口及其指向的版本目录为准。
pub fn managed_codex_owns_in(root: &Path, binary: Option<&Path>) -> bool {
    let Some(binary) = binary.and_then(|path| path.canonicalize().ok()) else {
        return false;
    };
    let Ok(root) = root.canonicalize() else {
        return false;
    };
    root.join("bin/codex")
        .canonicalize()
        .is_ok_and(|published| published == binary && is_managed_codex_version_path(&root, &binary))
}

/// 安装器发布的相对布局，在判断坏链接归属时也可检查其尚不存在的目标。
pub fn is_managed_codex_version_path(root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root.join("versions")) else {
        return false;
    };
    let mut components = relative.components();
    matches!(components.next(), Some(std::path::Component::Normal(_)))
        && components.as_path() == Path::new(MANAGED_CODEX_PROGRAM)
}

pub fn installed_managed_codex_bin_dir() -> Option<PathBuf> {
    let bin = managed_codex_bin_dir()?;
    let home = crate::pty::env::get_home_dir()?;
    let live = bin.join("codex");
    let target = std::fs::read_link(&live).ok()?;
    if !is_managed_codex_version_path(bin.parent()?, &target)
        || super::check_agent_host_path(&home, &target).is_err()
        || !is_executable(&target)
        || std::env::join_paths([&bin]).is_err()
    {
        return None;
    }
    Some(bin)
}

pub fn append_managed_codex_path(path: &str) -> String {
    let Some(bin) = installed_managed_codex_bin_dir() else {
        return path.to_owned();
    };
    if std::env::split_paths(path).any(|existing| existing == bin) {
        return path.to_owned();
    }
    std::env::join_paths(std::env::split_paths(path).chain(std::iter::once(bin)))
        .ok()
        .and_then(|value| value.into_string().ok())
        .unwrap_or_else(|| path.to_owned())
}

/// 纯合成(测试用):非空快照优先,否则进程 PATH。
fn runtime_path_from(snapshot: Option<&str>, process_path: &str) -> String {
    snapshot
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| process_path.to_owned())
}

/// 可注入三段来源的纯合成版本(测试用):登录 PATH + 进程 PATH +
/// well-known 候选里实际存在的目录,去重保序拼接。
fn augmented_path_with(
    login_path: Option<&str>,
    process_path: &str,
    home: &Path,
    extra_candidates: &[PathBuf],
    sep: char,
) -> String {
    let mut sources: Vec<&str> = Vec::new();
    if let Some(p) = login_path {
        sources.push(p);
    }
    sources.push(process_path);
    let mut merged = merge_path_entries(&sources, sep);
    let sep_str = sep.to_string();
    let mut all = well_known_candidates(home);
    all.extend(extra_candidates.iter().cloned());
    for dir in existing_dirs(all) {
        let s = dir.to_string_lossy().into_owned();
        if !merged.contains(&s) {
            merged.push(s);
        }
    }
    merged.join(&sep_str)
}

/// 把若干 PATH 字符串按 `sep` 拆开合并,去重(保留首次出现的顺序)、
/// 丢弃空段。纯函数。
fn merge_path_entries(sources: &[&str], sep: char) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for src in sources {
        for dir in src.split(sep) {
            if !dir.is_empty() && seen.insert(dir.to_string()) {
                out.push(dir.to_string());
            }
        }
    }
    out
}

/// well-known 安装目录候选(不做磁盘检查,纯函数):
/// homebrew 双架构前缀 + 用户家目录下常见的 agent / 工具链 bin。
fn well_known_candidates(home: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = [
        "/opt/homebrew/bin",
        "/opt/homebrew/sbin",
        "/usr/local/bin",
        "/usr/local/sbin",
    ]
    .iter()
    .map(PathBuf::from)
    .collect();
    if !home.as_os_str().is_empty() {
        for rel in [
            ".local/bin",
            "bin",
            ".kimi-code/bin",
            ".cargo/bin",
            ".volta/bin",
            ".bun/bin",
            ".deno/bin",
            ".asdf/shims",
            ".npm-global/bin",
            ".local/share/mise/shims",
            ".nodenv/shims",
            "Library/pnpm",
            "Library/Application Support/fnm/aliases/default/installation/bin",
            ".local/share/fnm/aliases/default/installation/bin",
            // opencode 原生安装器(https://opencode.ai/install)默认落盘目录
            ".opencode/bin",
        ] {
            dirs.push(home.join(rel));
        }
        // nvm:preferred(default alias / semver 最大)在前,其余版本 bin
        // 按 semver 降序兜底(2026-09-09,见 nvm_candidate_bins 注释)。
        dirs.extend(nvm_candidate_bins(&home.join(".nvm")));
    }
    // W3.1:Windows npm 全局 bin(%APPDATA%\npm)。npm prefix 默认就是
    // 这里,claude/kimi 的 .cmd shim 与 npm.cmd 同居。
    // W3.4:APPDATA 改为优先读进程 env,读不到再回退 home 拼接 ——
    // 漫游 profile / 域账号下 APPDATA 与 USERPROFILE 会分叉。
    if let Some(d) = windows_npm_roaming_dir(home, std::env::var("APPDATA").ok().as_deref()) {
        dirs.push(d);
    }
    dirs
}

/// Windows npm 全局 bin 的 well-known 候选(纯函数,macOS host 可测):
/// APPDATA env 优先(trim 后非空);读不到且 home 非空回退
/// <home>/AppData/Roaming/npm;两者都没有 → None(不产出相对路径)。
fn windows_npm_roaming_dir(home: &Path, appdata: Option<&str>) -> Option<PathBuf> {
    if let Some(a) = appdata.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(Path::new(a).join("npm"));
    }
    if home.as_os_str().is_empty() {
        return None;
    }
    Some(home.join("AppData/Roaming/npm"))
}

/// 过滤出磁盘上真实存在的目录。
fn existing_dirs(candidates: Vec<PathBuf>) -> Vec<PathBuf> {
    candidates.into_iter().filter(|d| d.is_dir()).collect()
}

/// nvm bin 目录选择(2026-08-21):先读 `<nvm>/alias/default` —— 那是
/// 用户「在用的版本」,跟终端里 `npm` 实际指向的一致;alias 缺失、
/// 内容不是版本号(如 `lts/*`)或指向的版本目录不存在时,退回
/// semver 最大。此前直接取 max,会把包装进用户从不使用的 nvm 版本
/// (如 default=v22 却装到 v24),detect 到的 CLI 版本随之错乱。
fn nvm_preferred_bin(nvm_root: &Path) -> Option<PathBuf> {
    let versions_dir = nvm_root.join("versions/node");
    if let Ok(alias) = std::fs::read_to_string(nvm_root.join("alias/default")) {
        let name = alias.trim();
        // alias 内容形如 "v22.16.0"(也容忍不带 v 前缀);解析失败即退回
        let stripped = name.strip_prefix('v').unwrap_or(name);
        if parse_nvm_version(&format!("v{stripped}")).is_some() {
            let bin = versions_dir.join(format!("v{stripped}")).join("bin");
            if bin.is_dir() {
                return Some(bin);
            }
        }
    }
    nvm_latest_bin(&versions_dir)
}

/// 在 nvm 的 versions/node 目录里选 semver 最大、且带 bin/ 子目录的
/// 版本。纯目录遍历,作为 default alias 不可用时的兜底。
fn nvm_latest_bin(versions_dir: &Path) -> Option<PathBuf> {
    let rd = std::fs::read_dir(versions_dir).ok()?;
    let mut best: Option<((u64, u64, u64), PathBuf)> = None;
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(ver) = name.to_str().and_then(parse_nvm_version) else {
            continue;
        };
        let bin = entry.path().join("bin");
        if !bin.is_dir() {
            continue;
        }
        if best.as_ref().is_none_or(|(b, _)| ver > *b) {
            best = Some((ver, bin));
        }
    }
    best.map(|(_, p)| p)
}

/// nvm 全部 bin 候选(2026-09-09):preferred 在前,其余版本 bin 按
/// semver 降序兜底。动机(live 套件抓到的真机缺口):CLI 只装在非默认
/// 版本时(opencode 只在 v22.16.0,default alias 指向 v24.20.0)单一
/// 候选导致 detect 报「未安装」。顺序即优先级 —— 命令在 preferred 里
/// 可解析时行为与 2026-08-21 的 alias 优先约定完全一致,其余版本只在
/// preferred 缺失该命令时登场;「装没装」优先于「是不是当前默认版本」。
fn nvm_candidate_bins(nvm_root: &Path) -> Vec<PathBuf> {
    let versions_dir = nvm_root.join("versions/node");
    let mut all: Vec<((u64, u64, u64), PathBuf)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&versions_dir) {
        for entry in rd.flatten() {
            let name = entry.file_name();
            let Some(ver) = name.to_str().and_then(parse_nvm_version) else {
                continue;
            };
            let bin = entry.path().join("bin");
            if bin.is_dir() {
                all.push((ver, bin));
            }
        }
    }
    all.sort_by_key(|b| std::cmp::Reverse(b.0));
    let preferred = nvm_preferred_bin(nvm_root);
    let mut out: Vec<PathBuf> = Vec::with_capacity(all.len());
    if let Some(p) = &preferred {
        out.push(p.clone());
    }
    out.extend(
        all.into_iter()
            .map(|(_, bin)| bin)
            .filter(|bin| preferred.as_ref() != Some(bin)),
    );
    out
}

/// 解析 nvm 版本目录名("v22.16.0")为可比较的 (major, minor, patch)。
/// 非三段数字的目录名(垃圾目录、旧 alias 残留)返回 None;第 4+ 段
/// ("v22.16.0.1")同样拒绝 —— 函数名叫 strict 就真的要 strict(review M2)。
fn parse_nvm_version(name: &str) -> Option<(u64, u64, u64)> {
    parse_version_triplet(name.strip_prefix('v')?)
}

pub(super) fn parse_version_triplet(v: &str) -> Option<(u64, u64, u64)> {
    let mut it = v.split('.');
    let ver = (
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
    );
    if it.next().is_some() {
        return None;
    }
    Some(ver)
}

pub fn command_available(command: &str) -> bool {
    find_on_path(command).is_some()
}

// ─── npm 全局 prefix 动态发现(W3.4,2026-08-28)─────────────────────────
//
// 事故背景:Windows 上 npm 全局 prefix 可被用户改到任意目录
// (`npm config set prefix`)。该目录不在注册表 PATH 时,kaya 用注册表
// PATH + well-known 候选永远搜不到它 —— Agents 管理中心装 claude 显示
// 「安装完成」,面板却仍「未安装」,新开终端也找不到命令。修复:直接问
// npm 本人(`npm prefix -g`),把真实 prefix 纳入搜索 PATH(本文件
// augmented_path)与子进程 PATH(run_shell / 用户 PTY 经
// `windows_child_path` 单点,2026-09-07)。
//
// 结果进程级缓存(OnceLock):detect 每次面板刷新都跑,不能每次 spawn
// npm。代价是 kaya 长驻期间 npm 首次才装好(此前连 npm 都没有)的场景
// 缓存为 None 不再重试 —— 安装后验证(agents_tauri)走的是不缓存的
// npm_prefix_with,warning 仍能给出;搜索集要重启 app 才补进 prefix。

/// npm 全局 prefix(进程级缓存,拿到才缓存 Some/None)。
/// 非 Windows 恒 None:Unix 布局的 prefix 推导成熟(npm_owns_package),
/// 动态发现是 Windows 定制 prefix 事故的修复。
pub fn npm_global_prefix() -> Option<PathBuf> {
    NPM_GLOBAL_PREFIX
        .get_or_init(discover_npm_global_prefix)
        .clone()
}

static NPM_GLOBAL_PREFIX: OnceLock<Option<PathBuf>> = OnceLock::new();

#[cfg(windows)]
fn discover_npm_global_prefix() -> Option<PathBuf> {
    // 不能用 augmented_path() 找 npm —— augmented_path 反向依赖
    // npm_global_prefix(),OnceLock 重入会死锁。注册表现读 ∪ 进程 PATH
    // 足够定位 npm(npm 自己都找不到时本来也装不了任何东西)。
    let registry = crate::pty::env::windows_registry_path().unwrap_or_default();
    let process = std::env::var("PATH").unwrap_or_default();
    let search = format!("{registry};{process}");
    let npm = find_on_path_in("npm", &search)?;
    // npm.cmd 要起同目录的 node.exe:bin 目录前置(与 agents_tauri
    // child_path_with_bin_dir 同一事故语义,2026-08-21)。
    let child_path = match npm.parent() {
        Some(dir) => format!("{};{search}", dir.display()),
        None => search,
    };
    npm_prefix_with(&npm, &child_path, NPM_PREFIX_TIMEOUT)
}

#[cfg(not(windows))]
fn discover_npm_global_prefix() -> Option<PathBuf> {
    None
}

/// 用**指定的** npm 查全局 prefix(`npm prefix -g`,显式 PATH,超时)。
/// 不缓存 —— 缓存入口是 npm_global_prefix();本函数供「必须用安装时
/// 同一个 npm」的安装后验证(agents_tauri)直接调用。失败/超时/输出
/// 为空静默 None。
pub fn npm_prefix_with(npm_bin: &Path, path_env: &str, timeout: Duration) -> Option<PathBuf> {
    query_global_prefix(npm_bin, &["prefix", "-g"], path_env, timeout)
}

/// 用选中的 Homebrew 查询真实 prefix，兼容 `brew` 的自定义快捷链接。
pub fn brew_prefix_with(brew_bin: &Path, path_env: &str, timeout: Duration) -> Option<PathBuf> {
    query_global_prefix(brew_bin, &["--prefix"], path_env, timeout)
}

// ─── Windows 子进程 PATH 合成单点(2026-09-07 env 三端一致性 P1)─────────
//
// 修复前三端各自为政:
//   - run_shell(run_shell.rs):快照 PATH primary + 注册表 extras,**无
//     npm prefix** —— 自定义 prefix 的用户,LLM 找不到 Agent Hub 能
//     detect、新开 tab 也能跑的 CLI;
//   - 用户 PTY(pty_tauri.rs):注册表 PATH **整体覆盖**快照 + npm
//     prefix —— 从定制终端启动 kaya 时进程 PATH 的额外条目被丢;
//   - agents detect(本文件 augmented_path):注册表 ∪ 进程 ∪
//     well-known ∪ npm prefix。
// 收敛为同一合成:快照 primary(用户配置优先,review round-3 语义)→
// 注册表现读 extras(W1.2:长驻期间新装工具可见)→ npm 动态 prefix
// (W3.4)。run_shell 与用户 PTY 都改调这里;IM turn 经 run_shell 的
// run_subprocess 自动继承。非 Windows 恒 None,调用方走既有快照路径,
// macOS / Linux 零行为变化。

/// Windows 子进程 PATH 合成(run_shell / 用户 PTY 共用入口)。
/// `snapshot_path` 是 boot 快照(= 进程 env)里的 PATH;注册表与 npm
/// prefix 现读。注册表读不到时返回 None —— 调用方必须回落既有快照
/// 注入路径,绝不能用残缺合成值覆盖子进程 PATH。
pub fn windows_child_path(snapshot_path: Option<&str>) -> Option<String> {
    #[cfg(windows)]
    {
        let registry = crate::pty::env::windows_registry_path();
        let prefix = npm_global_prefix().map(|p| p.to_string_lossy().into_owned());
        // SystemRoot 保底(2026-10-10):进程 env 取(std::env::var 在
        // Windows 大小写不敏感);SystemRoot 是 OS 合成变量,正常环境
        // 必然存在,取不到时 ensure_system_dirs 原样放行不补段。
        let system_root = std::env::var("SystemRoot").ok();
        windows_child_path_with(
            snapshot_path,
            registry.as_deref(),
            prefix.as_deref(),
            system_root.as_deref(),
        )
    }
    #[cfg(not(windows))]
    {
        let _ = snapshot_path;
        None
    }
}

/// 保底 System32(2026-10-10,curl 找不到 bug 修复,Windows Terminal
/// 同款做法):合成结果缺 `<SystemRoot>\system32`(小写比对)且
/// SystemRoot 可知时补到尾部。注册表 Machine PATH 惯用
/// `%SystemRoot%\system32`,展开失败(洞 A 修复前的死段)或快照残缺
/// 都会让 curl.exe / where.exe 这类 System32 自带工具在 kaya 子进程
/// 里不可见 —— 用户自己的 PowerShell 能找到,kaya 里找不到。
/// 纯函数,macOS host 可测。
/// 注意本保底只护「合成出来的 path」:注册表读取本身失败时
/// windows_child_path_with 在到达这里之前就返回 None(调用方回落
/// boot 快照),快照路径没有任何 System32 保底 —— 那是刻意的
/// (注册表缺失时不值得为 prefix 单独覆盖 PATH)。
fn ensure_system_dirs(path: String, system_root: Option<&str>) -> String {
    let Some(root) = system_root.filter(|r| !r.is_empty()) else {
        return path;
    };
    let root = root.trim_end_matches(['\\', '/']);
    let system32 = format!("{root}\\System32");
    let present = path.split(';').any(|seg| {
        seg.trim_end_matches(['\\', '/'])
            .eq_ignore_ascii_case(&system32)
    });
    if present {
        path
    } else if path.is_empty() {
        system32
    } else {
        format!("{path};{system32}")
    }
}

/// 纯函数核心(macOS host 可测,与 npm_owns_package_flavor 同模式):
/// 快照在前,注册表与 npm prefix 按序追加,大小写不敏感去重
/// (pty::env::merge_windows_path_entries 语义);注册表缺失/为空 → None
/// (prefix 单独不值一次 PATH 覆盖:合成值会清掉 PATH 其余部分)。
/// 收尾过 ensure_system_dirs 保底 System32(2026-10-10)。
pub fn windows_child_path_with(
    snapshot_path: Option<&str>,
    registry_path: Option<&str>,
    npm_prefix: Option<&str>,
    system_root: Option<&str>,
) -> Option<String> {
    let registry = registry_path.filter(|r| !r.is_empty())?;
    let base = match snapshot_path {
        Some(snap) if !snap.is_empty() => {
            crate::pty::env::merge_windows_path_entries(snap, registry)
        }
        _ => registry.to_string(),
    };
    let merged = match npm_prefix {
        Some(prefix) if !prefix.is_empty() => {
            crate::pty::env::merge_windows_path_entries(&base, prefix)
        }
        _ => base,
    };
    Some(ensure_system_dirs(merged, system_root))
}

/// `npm prefix -g` 输出解析(纯函数):最后一个非空行 trim 后即为
/// prefix;空输出 → None。
fn read_global_prefix(stdout: impl std::io::Read) -> Option<PathBuf> {
    use std::io::{BufRead, BufReader};

    const PREFIX_OUTPUT_LIMIT: u64 = 4096;
    let mut reader = BufReader::new(stdout.take(PREFIX_OUTPUT_LIMIT + 1));
    let mut line = String::new();
    let mut total = 0;
    loop {
        line.clear();
        let bytes = reader.read_line(&mut line).ok()?;
        total += bytes;
        if bytes == 0 || total as u64 > PREFIX_OUTPUT_LIMIT {
            return None;
        }
        let path = Path::new(line.trim());
        if path.is_absolute() {
            return Some(path.to_owned());
        }
    }
}

/// 只接纳成功退出、且在同一时限内读取到的绝对 prefix。
/// PATH 由调用方传入，避免 npm prefix 探测重入 augmented_path 的缓存。
fn query_global_prefix(
    bin: &Path,
    args: &[&str],
    path_env: &str,
    timeout: Duration,
) -> Option<PathBuf> {
    if !outside_chat_data(bin) {
        return None;
    }
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .env("PATH", path_env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // W1.1 同款:npm.cmd 是控制台 exe,探测不得闪窗口。
    crate::process::no_window(&mut cmd);
    let mut child = cmd.spawn().ok()?;
    drop(cmd);
    let stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(read_global_prefix(stdout));
    });
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return None,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    // 即使程序已正常退出，启动脚本派生的进程也可能还持有 stdout。
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    rx.recv_timeout(remaining).ok().flatten()
}

/// run_version 的读线程:把一条 piped 子进程流读到 EOF,经 channel 回传
/// `(流标记, 文本)`。stdout / stderr 各挂一个 —— 少 drain 任意一条都会
/// 让大输出在 pipe buffer 上阻塞子进程。
fn drain_stream<R: std::io::Read + Send + 'static>(
    stream: u8,
    pipe: Option<R>,
    tx: std::sync::mpsc::Sender<(u8, Option<String>)>,
    limit: Option<u64>,
) {
    let Some(mut pipe) = pipe else { return };
    std::thread::spawn(move || {
        use std::io::Read;

        let mut text = String::new();
        let output = match limit {
            Some(limit) => (&mut pipe)
                .take(limit + 1)
                .read_to_string(&mut text)
                .ok()
                .filter(|&size| size as u64 <= limit)
                .map(|_| text),
            None => {
                let _ = pipe.read_to_string(&mut text);
                Some(text)
            }
        };
        let _ = tx.send((stream, output));
    });
}

/// 运行 `<bin> <args>`，超时；返回 stdout+stderr 合并文本
///（部分 CLI 把版本打到 stderr）。超时时 kill 子进程并返回 None。
/// 仍直接持有 `Child`（`try_wait()` 轮询 50ms），超时/异常都能 `kill()`
/// 掉真正挂住的进程。
///
/// 2026-09-12:**读线程并发 drain stdout / stderr**。旧实现在进程退出后
/// 才读管道,输出超过 pipe buffer(Windows 典型 4~64KB,macOS 实测 64KB)
/// 时子进程阻塞在 write 上永不退出 → 一路等到超时被 kill 丢成 None。
/// `codex debug models --bundled`(~500KB)因此从未产出过模型 catalog,
/// 用户侧表现为「配了模型但 codex 找不到」。两条流各起一个 reader 线程,
/// 结果经 channel 回传;超时仍 kill + 返回 None。
pub fn run_version(bin: &Path, args: &[String], timeout: Duration) -> Option<String> {
    run_cli_probe(bin, args, timeout, None, || true)
}

/// 输出有界的身份探测还要求进程正常退出，且两条流都完整读回。
fn run_cli_probe(
    bin: &Path,
    args: &[String],
    timeout: Duration,
    output_limit: Option<u64>,
    still_current: impl Fn() -> bool,
) -> Option<String> {
    use std::sync::mpsc;

    if !outside_chat_data(bin) {
        return None;
    }
    let mut cmd = Command::new(bin);
    cmd.args(args)
        // 2026-08-20:npm 全局包装的 CLI(claude/kimi 等)shebang 是
        // `#!/usr/bin/env node` —— bin 本身用绝对路径找到了,但它
        // spawn node 时仍要看子进程 PATH。GUI app 的 launchd PATH 里
        // 没有 nvm/brew,注入补全后的 PATH 版本探测才不会空输出。
        .env("PATH", augmented_path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // W1.1(2026-08-25):--version 探测同样抑制控制台弹窗。
    crate::process::no_window(&mut cmd);
    if !still_current() {
        return None;
    }
    let mut child = cmd.spawn().ok()?;

    // 先挂 reader 再轮询,顺序不能反(反了就是旧实现的大输出死锁)。
    // 0 = stdout、1 = stderr,合并顺序与旧实现一致(stdout 在前)。
    let (tx, rx) = mpsc::channel();
    drain_stream(0, child.stdout.take(), tx.clone(), output_limit);
    drain_stream(1, child.stderr.take(), tx.clone(), output_limit);
    // 只留 reader 手里的发送端:两条流都结束(EOF)后 recv 才会断开。
    drop(tx);

    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if output_limit.is_some() && !status.success() {
                    return None;
                }
                break;
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline || !still_current() {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    // 进程已退出 → pipe 写端关闭,reader 随即读到 EOF。recv_timeout 是
    // 有界兜底:极端的孙进程仍持有写端时最多等 1s,不无限挂住调用方。
    let mut out = String::new();
    let mut err = String::new();
    for _ in 0..2 {
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok((0, Some(text))) => out = text,
            Ok((1, Some(text))) => err = text,
            _ if output_limit.is_some() => return None,
            _ => break,
        }
    }
    Some(out + &err)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AgyBinaryStamp {
    path: PathBuf,
    size: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    file_id: (u64, u64, i64, i64),
}

impl AgyBinaryStamp {
    pub(crate) fn read(bin: &Path) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        let path = bin.canonicalize().ok()?;
        let meta = path.metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        Some(Self {
            path,
            size: meta.len(),
            modified: meta.modified().ok()?,
            #[cfg(unix)]
            file_id: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
        })
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn cached_verdict(&self) -> Option<bool> {
        AGY_HELP_PROBES.lock().unwrap().iter().find_map(|probe| {
            (&probe.stamp == self
                && (probe.found || probe.checked.elapsed() < Duration::from_secs(10)))
            .then_some(probe.found)
        })
    }

    #[cfg(unix)]
    pub(crate) fn verify_installed(
        &self,
        entry: &AgentEntry,
        may_probe: impl Fn() -> bool,
    ) -> bool {
        AgyBinaryLookup::default().matches_if(entry, &self.path, may_probe)
            && self.cached_verdict() == Some(true)
    }
}

struct AgyHelpProbe {
    stamp: AgyBinaryStamp,
    checked: std::time::Instant,
    found: bool,
}

// 缓存读取与探测串行器分离。冷启动、watcher 和安装探测同时遇到
// 同一文件时，等待方复用已有结果，不叠加 --help 子进程。
static AGY_HELP_PROBES: Mutex<VecDeque<AgyHelpProbe>> = Mutex::new(VecDeque::new());
static AGY_HELP_PROBE_LANE: Mutex<()> = Mutex::new(());

fn is_antigravity_cli_binary(bin: &Path) -> bool {
    probe_antigravity_cli_binary(bin, || true)
}

fn probe_antigravity_cli_binary(bin: &Path, may_probe: impl Fn() -> bool) -> bool {
    #[cfg(windows)]
    if !bin
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        return false;
    }
    let Some(stamp) = AgyBinaryStamp::read(bin) else {
        return false;
    };
    // watcher、已安装探测和启动预检共享本地、有限的身份缓存。
    // 更新替换文件即失效；失败缓存也允许重新探测短暂不可用的副本。
    if let Some(found) = stamp.cached_verdict() {
        return found;
    }
    let _probe = AGY_HELP_PROBE_LANE.lock().unwrap();
    if let Some(found) = stamp.cached_verdict() {
        return found;
    }
    if !may_probe() || AgyBinaryStamp::read(bin).as_ref() != Some(&stamp) {
        return false;
    }
    let canceled = std::cell::Cell::new(false);
    let output = run_cli_probe(
        &stamp.path,
        &["--help".into()],
        VERSION_TIMEOUT,
        Some(AGY_HELP_BYTES),
        || {
            if !may_probe() {
                canceled.set(true);
            }
            !canceled.get()
        },
    );
    if canceled.get() {
        return false;
    }
    let has_signature = output.as_deref().is_some_and(|help| {
        let mut conversation = false;
        let mut acp = false;
        for line in help.lines() {
            match line.split_whitespace().next() {
                Some("--conversation") => conversation = true,
                Some("acp") => {
                    acp |= line.contains("Agent Client Protocol") && line.contains("stdio")
                }
                _ => {}
            }
        }
        conversation && acp
    });
    if AgyBinaryStamp::read(bin).as_ref() != Some(&stamp) {
        return false;
    }
    let mut probes = AGY_HELP_PROBES.lock().unwrap();
    probes.retain(|probe| probe.stamp.path != stamp.path);
    if probes.len() >= 32 {
        probes.pop_front();
    }
    probes.push_back(AgyHelpProbe {
        stamp,
        checked: std::time::Instant::now(),
        found: has_signature,
    });
    has_signature
}

pub(super) fn agent_path_candidates<'a>(
    command: &'a str,
    path: &'a str,
) -> impl Iterator<Item = PathBuf> + 'a {
    let sep = if cfg!(windows) { ';' } else { ':' };
    path.split(sep)
        .filter_map(move |dir| find_on_path_in(command, dir))
}

fn find_agent_command_on_search_path(entry: &AgentEntry, command: &str) -> Option<PathBuf> {
    if entry.is_antigravity_cli() {
        agent_path_candidates(command, &augmented_path()).find(|bin| is_antigravity_cli_binary(bin))
    } else if entry.id == "codex" {
        let rt = runtime_path();
        if codex_command_blocked_in(command, &rt) {
            return None;
        }
        if let Some(bin) = find_agent_runtime_binary(entry, command, &rt) {
            return Some(bin);
        }
        let search = augmented_path();
        if codex_command_blocked_in(command, &search) {
            return None;
        }
        find_on_path_in(command, &search)
    } else {
        find_on_path(command)
    }
}

/// 启动和续聊只能预检当前 PATH 会实际命中的副本。
pub fn find_agent_runtime_binary(entry: &AgentEntry, command: &str, path: &str) -> Option<PathBuf> {
    find_on_path_in(command, path)
        .filter(|bin| !entry.is_antigravity_cli() || is_antigravity_cli_binary(bin))
}

/// 受控启动只接受可以在运行时 PATH 查找的命令名。
pub fn launch_command_token(command: &str) -> Option<&str> {
    if command.is_empty() || command.len() > 4096 || command.chars().any(char::is_control) {
        return None;
    }
    command.split_ascii_whitespace().next().filter(|token| {
        token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            && token.bytes().any(|b| b.is_ascii_alphanumeric())
    })
}

pub fn find_agent_launch_binary(entry: &AgentEntry, path: &str) -> Option<PathBuf> {
    let command = entry.effective_launch_command();
    find_agent_runtime_binary(entry, launch_command_token(&command)?, path)
}

/// 只在一次前台祖先链或 ConPTY 子树采样内复用 PATH 查找结果。
/// 下一次采样重取 PATH；匹配时仍复核当前可执行文件及帮助签名。
#[derive(Default)]
pub(super) struct AgyBinaryLookup(std::cell::OnceCell<Vec<PathBuf>>);

impl AgyBinaryLookup {
    pub(super) fn matches(&self, entry: &AgentEntry, executable: &Path) -> bool {
        self.matches_if(entry, executable, || true)
    }

    fn matches_if(
        &self,
        entry: &AgentEntry,
        executable: &Path,
        may_probe: impl Fn() -> bool,
    ) -> bool {
        let candidates = self.0.get_or_init(|| {
            let path = augmented_path();
            entry
                .effective_commands()
                .into_iter()
                .flat_map(|command| agent_path_candidates(command, &path))
                .collect()
        });
        if candidates.is_empty() {
            return false;
        }
        let Ok(executable) = executable.canonicalize() else {
            return false;
        };
        candidates.iter().any(|bin| {
            bin.canonicalize()
                .is_ok_and(|candidate| candidate == executable)
                && probe_antigravity_cli_binary(bin, &may_probe)
        })
    }
}

pub fn version_for_binary(entry: &AgentEntry, path: &Path) -> Option<String> {
    let pattern = entry.detect.version_regex.as_deref()?;
    let text = run_version(path, &entry.detect.version_args, VERSION_TIMEOUT)?;
    regex::Regex::new(pattern)
        .ok()?
        .captures(&text)?
        .get(1)
        .map(|m| m.as_str().to_owned())
}

pub fn detect_agent(entry: &AgentEntry) -> DetectResult {
    detect_agent_with(entry, &app_bundle_dirs())
}

/// 并行探测全部 agent(2026-08-21:agents_list 此前串行逐个跑
/// `--version`,npm 包装 CLI 实测每个 1~2.2s,5 个 agent 面板首开白屏 5s+;
/// claude 还会顶满 2s 超时)。scoped threads 并发探测,结果保持输入顺序;
/// 单个探测线程 panic 时该位降级为「未安装」,不让整个列表失败。
pub fn detect_all_parallel(entries: &[AgentEntry]) -> Vec<DetectResult> {
    std::thread::scope(|s| {
        let handles: Vec<_> = entries
            .iter()
            .map(|e| s.spawn(|| detect_agent(e)))
            .collect();
        handles
            .into_iter()
            .enumerate()
            .map(|(i, h)| {
                // panic 降级为「未安装」不让整表失败,但必须留痕 ——
                // 静默吞掉的话症状是面板莫名「未安装」,无从排查(review)。
                h.join().unwrap_or_else(|e| {
                    let msg = e
                        .downcast_ref::<&str>()
                        .map(|s| (*s).to_string())
                        .or_else(|| e.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "non-string panic payload".into());
                    eprintln!("detect_all_parallel: agent[{i}] probe panicked: {msg}");
                    DetectResult {
                        installed: false,
                        version: None,
                    }
                })
            })
            .collect()
    })
}

/// 可注入应用束搜索目录的版本(测试用)。
pub fn detect_agent_with(entry: &AgentEntry, bundle_dirs: &[PathBuf]) -> DetectResult {
    detect_agent_with_lookup(entry, bundle_dirs, |command| {
        find_agent_command_on_search_path(entry, command)
    })
}

/// 查找该 Agent 的诊断路径。Codex 优先显示实际启动入口；当首命中位于受限 Chat 数据目录
/// 触发拦截时 fail-closed 返回 `None`，不回退到备用副本；仅缺失时才按 `effective_commands` 诊断回退。
pub fn find_agent_bin(entry: &AgentEntry) -> Option<PathBuf> {
    let codex_paths = (entry.id == "codex").then(|| (runtime_path(), augmented_path()));
    let codex_refs = codex_paths
        .as_ref()
        .map(|(runtime, search)| (runtime.as_str(), search.as_str()));
    select_agent_binary(entry, codex_refs, |command| {
        find_agent_command_on_search_path(entry, command)
    })
}

fn select_agent_binary(
    entry: &AgentEntry,
    codex_paths: Option<(&str, &str)>,
    find: impl Fn(&str) -> Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some((runtime, search)) = codex_paths {
        match resolve_codex_launch_binary_in(entry, runtime, search) {
            CodexBinaryResolution::Found(bin) => return Some(bin),
            CodexBinaryResolution::Blocked => return None,
            CodexBinaryResolution::Missing => {}
        }
    }
    entry.effective_commands().into_iter().find_map(|command| {
        find(command).filter(|bin| !entry.is_antigravity_cli() || is_antigravity_cli_binary(bin))
    })
}

/// 探测核心,PATH 查找可注入(测试用闭包给定「哪个名字命中哪个 bin」,
/// 不动进程级 augmented_path)。
fn detect_agent_with_lookup(
    entry: &AgentEntry,
    bundle_dirs: &[PathBuf],
    find: impl Fn(&str) -> Option<PathBuf>,
) -> DetectResult {
    let codex_paths = (entry.id == "codex").then(|| (runtime_path(), augmented_path()));
    let codex_refs = codex_paths
        .as_ref()
        .map(|(runtime, search)| (runtime.as_str(), search.as_str()));
    if let Some(bin) = select_agent_binary(entry, codex_refs, find) {
        return DetectResult {
            installed: true,
            version: version_for_binary(entry, &bin),
        };
    }
    // 无 CLI 的 GUI 应用:看应用束是否存在,
    // 版本从 Contents/Info.plist 读(2026-08-21:此前一律「版本未知」)。
    if let Some(bundle) = entry
        .detect
        .app_bundle
        .as_ref()
        .filter(|_| !entry.is_antigravity_cli())
    {
        if let Some(dir) = bundle_dirs
            .iter()
            .find(|d| d.join(format!("{bundle}.app")).is_dir())
        {
            let plist = dir
                .join(format!("{bundle}.app"))
                .join("Contents/Info.plist");
            return DetectResult {
                installed: true,
                version: app_bundle_version(&plist),
            };
        }
    }
    DetectResult {
        installed: false,
        version: None,
    }
}

/// 从 .app 的 `Contents/Info.plist` 读 CFBundleShortVersionString。
/// XML plist 直接正则抽取;二进制 plist(bplist 魔数)交给系统
/// plutil —— 不为读一个版本号引入 plist 解析依赖。读不到/为空返回
/// None(面板回落「版本未知」)。
fn app_bundle_version(plist: &Path) -> Option<String> {
    let text = std::fs::read_to_string(plist).ok()?;
    if text.starts_with("bplist") {
        let out = run_version(
            Path::new("/usr/bin/plutil"),
            &[
                "-extract".into(),
                "CFBundleShortVersionString".into(),
                "raw".into(),
                "-o".into(),
                "-".into(),
                plist.to_string_lossy().into_owned(),
            ],
            VERSION_TIMEOUT,
        )?;
        let v = out.trim();
        return (!v.is_empty()).then(|| v.to_string());
    }
    let re = regex::Regex::new(r"<key>CFBundleShortVersionString</key>\s*<string>([^<]+)</string>")
        .ok()?;
    re.captures(&text)?
        .get(1)
        .map(|m| m.as_str().trim().to_string())
        .filter(|v| !v.is_empty())
}

/// 应用束搜索目录:/Applications + ~/Applications(用户级安装)。
fn app_bundle_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![PathBuf::from("/Applications")];
    // home 走单点 get_home_dir(Windows 移植 Phase 1a)。
    if let Some(home) = crate::pty::env::get_home_dir() {
        dirs.push(home.join("Applications"));
    }
    dirs
}

/// 纯函数版本:在给定目录列表里找 <name>.app(测试可注入临时目录)。
pub fn app_bundle_exists_in(name: &str, dirs: &[PathBuf]) -> bool {
    dirs.iter().any(|d| d.join(format!("{name}.app")).is_dir())
}

#[cfg(test)]
pub(super) struct TestHomeGuard {
    previous_home: Option<std::ffi::OsString>,
    previous_userprofile: Option<std::ffi::OsString>,
    _dir: tempfile::TempDir,
    // 锁必须声明在最后：Rust 先跑 Drop::drop 恢复 HOME/USERPROFILE，再按字段声明
    // 顺序先清理 `_dir`，最后释放 `HOME_ENV_LOCK`。
    _lock: parking_lot::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl Drop for TestHomeGuard {
    fn drop(&mut self) {
        match self.previous_home.take() {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        match self.previous_userprofile.take() {
            Some(v) => std::env::set_var("USERPROFILE", v),
            None => std::env::remove_var("USERPROFILE"),
        }
    }
}

#[cfg(test)]
pub(super) fn test_home_guard() -> TestHomeGuard {
    let lock = crate::history::io::HOME_ENV_LOCK.lock();
    let dir = tempfile::tempdir().unwrap();
    let previous_home = std::env::var_os("HOME");
    let previous_userprofile = std::env::var_os("USERPROFILE");
    std::env::set_var("HOME", dir.path());
    std::env::set_var("USERPROFILE", dir.path());
    TestHomeGuard {
        previous_home,
        previous_userprofile,
        _dir: dir,
        _lock: lock,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn agy_detection_rejects_old_ide_launcher_and_uses_verified_alias() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let ide = temp.path().join("agy");
        let cli = temp.path().join("renamed-agy");
        std::fs::write(
            &ide,
            "#!/bin/sh\nprintf '1.5.19\\nUsage: antigravity [options] [paths]\\n'\n",
        )
        .unwrap();
        std::fs::write(
            &cli,
            "#!/bin/sh\ncase \"$1\" in\n--help) printf 'Usage of agy:\\n  --conversation   Resume by ID\\n  acp   Start the Agent Client Protocol (ACP) stdio server\\n';;\n--version) printf '1.5.19\\n';;\nesac\n",
        )
        .unwrap();
        for bin in [&ide, &cli] {
            std::fs::set_permissions(bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut entry = make_entry("agy", Some(r"(\d+\.\d+\.\d+)"));
        entry.id = "antigravity-cli".into();
        entry.extra_commands = vec!["renamed-agy".into()];
        assert_eq!(
            detect_agent_with_lookup(&entry, &[], |name| (name == "agy").then(|| ide.clone())),
            DetectResult {
                installed: false,
                version: None
            },
        );
        assert_eq!(
            detect_agent_with_lookup(&entry, &[], |name| match name {
                "agy" => Some(ide.clone()),
                "renamed-agy" => Some(cli.clone()),
                _ => None,
            }),
            DetectResult {
                installed: true,
                version: Some("1.5.19".into())
            },
        );
    }

    #[cfg(unix)]
    #[test]
    fn agy_runtime_path_rejects_the_ide_that_shadows_a_verified_cli() {
        use std::os::unix::fs::PermissionsExt;

        let ide_dir = tempfile::tempdir().unwrap();
        let cli_dir = tempfile::tempdir().unwrap();
        let old = ide_dir.path().join("agy");
        let new = cli_dir.path().join("agy");
        std::fs::write(&old, "#!/bin/sh\nprintf 'Usage: antigravity [paths]\\n'\n").unwrap();
        std::fs::write(
            &new,
            "#!/bin/sh\nprintf 'Usage of agy:\\n  --conversation   Resume by ID\\n  acp   Start the Agent Client Protocol (ACP) stdio server\\n'\n",
        )
        .unwrap();
        for bin in [&old, &new] {
            std::fs::set_permissions(bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut entry = make_entry("agy", Some(r"(\d+\.\d+\.\d+)"));
        entry.id = "antigravity-cli".into();
        let list = std::env::join_paths([ide_dir.path(), cli_dir.path()]).unwrap();
        let path = list.to_str().unwrap();
        assert_eq!(
            agent_path_candidates("agy", path).find(|bin| is_antigravity_cli_binary(bin)),
            Some(new.clone())
        );
        assert_eq!(find_agent_runtime_binary(&entry, "agy", path), None);
        assert_eq!(
            find_agent_runtime_binary(&entry, "agy", cli_dir.path().to_str().unwrap()),
            Some(new)
        );
    }
    use crate::agents::catalog::{AgentEntry, DetectSpec, InstallSpec, LaunchSpec};

    fn make_entry(command: &str, regex: Option<&str>) -> AgentEntry {
        AgentEntry {
            id: "test".into(),
            display_name: "Test".into(),
            homepage: None,
            collaborative: false,
            interaction_patterns: Vec::new(),
            idle_patterns: Vec::new(),
            busy_patterns: Vec::new(),
            status_patterns: None,
            status_dimensions: Default::default(),
            detect: DetectSpec {
                command: command.into(),
                aliases: Vec::new(),
                version_args: vec!["--version".into()],
                version_regex: regex.map(|s| s.into()),
                app_bundle: None,
            },
            install: InstallSpec::default(),
            launch: LaunchSpec {
                command: command.into(),
                resume_command: None,
            },
            extra_commands: Vec::new(),
        }
    }

    /// Unix PATH 语义(`:` 分隔 + 执行位)。Windows CI 修复(2026-08-25)
    /// `#[cfg(unix)]` 门控:Windows 上 find_on_path_in 是刻意的 fail-closed
    /// 降级(`:` 拆不开含盘符的 Windows PATH,几乎不命中,见函数头注释),
    /// 本用例锁的 Unix 行为在 Windows 上本来就不成立。
    #[cfg(unix)]
    #[test]
    fn find_on_path_in_finds_executable() {
        let _home = test_home_guard();
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("fake-agent");
        std::fs::write(&bin, "#!/bin/sh\necho 0.1.0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path_env = format!("/nonexistent:{}", dir.path().display());
        assert_eq!(find_on_path_in("fake-agent", &path_env), Some(bin.clone()));
        // 无执行位 → 找不到
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(find_on_path_in("fake-agent", &path_env), None);
        }
    }

    // ─── find_on_path_in Windows 语义(W3.1,2026-08-25)——

    #[test]
    fn parse_pathext_normalizes_and_defaults() {
        assert_eq!(
            parse_pathext(".COM;.EXE;.BAT;.CMD"),
            vec![".com", ".exe", ".bat", ".cmd"]
        );
        // 缺前导点补点;空段丢弃;空输入给默认三件套。
        assert_eq!(parse_pathext("exe;;cmd"), vec![".exe", ".cmd"]);
        assert_eq!(parse_pathext(""), vec![".exe", ".cmd", ".bat"]);
    }

    #[test]
    fn find_on_path_in_windows_splits_semicolon_and_tries_pathext() {
        let dir = tempfile::tempdir().unwrap();
        let nodejs = dir.path().join(r"C:\Program Files\nodejs"); // 段内含盘符冒号
        std::fs::create_dir_all(&nodejs).unwrap();
        // Windows 上 npm 的可用 shim 是 npm.cmd;裸 npm(bash 脚本)存在但不可 exec。
        std::fs::write(nodejs.join("npm"), "#!/bin/sh\n").unwrap();
        std::fs::write(nodejs.join("npm.cmd"), "@echo off\n").unwrap();
        let path_env = format!(r"C:\Windows\system32;{}", nodejs.display());
        let found = find_on_path_in_windows("npm", &path_env, &parse_pathext(""));
        assert_eq!(found, Some(nodejs.join("npm.cmd")));
    }

    #[test]
    fn find_on_path_in_windows_quoted_segments_and_explicit_ext() {
        let dir = tempfile::tempdir().unwrap();
        let ps = dir.path().join("PowerShell 7");
        std::fs::create_dir_all(&ps).unwrap();
        std::fs::write(ps.join("pwsh.exe"), "x").unwrap();
        // 带引号段 + 显式扩展名查询(如 curl.exe)
        let path_env = format!(r#""{}";C:\Windows"#, ps.display());
        assert_eq!(
            find_on_path_in_windows("pwsh.exe", &path_env, &parse_pathext("")),
            Some(ps.join("pwsh.exe"))
        );
    }

    #[test]
    fn find_on_path_in_windows_skips_bare_shim_without_ext() {
        // 裸 npm(POSIX shell 脚本)在 Windows 不可 CreateProcess —— 不得命中。
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("npm"), "#!/bin/sh\n").unwrap();
        assert_eq!(
            find_on_path_in_windows("npm", &dir.path().display().to_string(), &parse_pathext("")),
            None
        );
    }

    #[test]
    fn augmented_path_with_windows_sep_and_candidates() {
        let dir = tempfile::tempdir().unwrap();
        let npm_global = dir.path().join("npm-global");
        std::fs::create_dir_all(&npm_global).unwrap();
        let merged = augmented_path_with(
            Some(r"C:\Windows;C:\Tools"),
            r"C:\Windows",
            Path::new("/nonexistent-home"),
            std::slice::from_ref(&npm_global),
            ';',
        );
        // sep 连接、去重、extra 候选追加(且真实存在才追加)。
        // host 可移植性(2026-08-25 自审修正):macOS host / CI runner 上
        // /usr/local/bin 等 Unix well-known 目录真实存在,会被合法追加到
        // extra 候选之前 —— 精确等值断言只在「无 homebrew 的 Windows」
        // 成立,改为锁语义本身:
        let parts: Vec<&str> = merged.split(';').collect();
        // `;` 拆分/连接(盘符冒号不被拆碎)+ 跨来源去重(C:\Windows 一次)
        assert_eq!(&parts[..2], &[r"C:\Windows", r"C:\Tools"]);
        assert_eq!(
            parts.iter().filter(|p| **p == r"C:\Windows").count(),
            1,
            "dedupe across sources: {merged}"
        );
        assert!(
            !parts.iter().any(|p| *p == "C"),
            "盘符冒号不得被拆分: {merged}"
        );
        // extra 候选真实存在 → 追加在末尾
        assert_eq!(parts.last().unwrap(), &npm_global.display().to_string());
    }

    /// 依赖 PATH 里真实可执行文件(/bin/echo)的端到端探测。Windows CI
    /// 修复(2026-08-25)`#[cfg(unix)]` 门控:Windows 的 find_on_path
    /// fail-closed(见 find_on_path_in 头注释),`echo` 也不是 Windows
    /// 可执行文件,detect 一律落「未安装」—— 该降级本身是有意的。
    #[cfg(unix)]
    #[test]
    fn detect_agent_installed_with_version() {
        let _home = test_home_guard();
        // /bin/echo 一定存在；version_args 传要打印的文本，regex 抓 semver。
        let entry = make_entry("echo", Some(r"(\d+\.\d+\.\d+)"));
        // echo 的 "版本输出" 就是它的参数本身 —— version_args 里放假版本号。
        let mut entry = entry;
        entry.detect.version_args = vec!["9.8.7".into()];
        let result = detect_agent(&entry);
        assert!(result.installed);
        assert_eq!(result.version.as_deref(), Some("9.8.7"));
    }

    #[test]
    fn detect_agent_not_installed() {
        let _home = test_home_guard();
        let entry = make_entry("kaya-definitely-not-a-real-binary-xyz", None);
        let result = detect_agent(&entry);
        assert!(!result.installed);
        assert_eq!(result.version, None);
    }

    // === 改名覆盖层 detect(2026-09-13):override 名命中 + 版本走命中 bin ===

    /// builtin 名找不到、override 名命中 → installed,且 `--version`
    /// 跑的是 override 名对应的 bin(版本号从它的输出抽取)。
    /// cfg(unix):fixture 是 sh 脚本 + 执行位,Windows 语义由
    /// find_on_path_in_windows 纯函数与 running.rs 的归一测试覆盖。
    #[cfg(unix)]
    #[test]
    fn detect_hits_override_command_and_reads_version_from_it() {
        let _home = test_home_guard();
        let dir = tempfile::tempdir().unwrap();
        let alias_bin = dir.path().join("myclaude");
        std::fs::write(&alias_bin, "#!/bin/sh\necho 'claude 2.3.4'\n").unwrap();
        make_executable(&alias_bin);
        let alias_path = alias_bin.clone();
        let mut entry = make_entry("claude", Some(r"(\d+\.\d+\.\d+)"));
        entry.extra_commands = vec!["myclaude".into()];
        let result = detect_agent_with_lookup(&entry, &[], move |name| {
            (name == "myclaude").then(|| alias_path.clone())
        });
        assert!(result.installed, "override 名命中即 installed");
        assert_eq!(
            result.version.as_deref(),
            Some("2.3.4"),
            "版本抽取必须走实际命中的 bin"
        );
    }

    #[cfg(unix)]
    #[test]
    fn codex_version_follows_the_effective_runtime_launcher() {
        let _home = test_home_guard();
        let bin = tempfile::tempdir().unwrap();
        for (command, version) in [("codex", "0.177.0"), ("cx", "0.177.1")] {
            let path = bin.path().join(command);
            std::fs::write(&path, format!("#!/bin/sh\necho 'codex-cli {version}'\n")).unwrap();
            make_executable(&path);
        }
        let mut entry = make_entry("codex", Some(r"(\d+\.\d+\.\d+)"));
        entry.extra_commands = vec!["cx".into()];
        let path = bin.path().to_str().unwrap();
        let find = |command: &str| find_on_path_in(command, path);
        let selected = select_agent_binary(&entry, Some((path, path)), find).unwrap();
        assert_eq!(selected, bin.path().join("cx"));
        assert_eq!(
            version_for_binary(&entry, &selected).as_deref(),
            Some("0.177.1")
        );

        std::fs::remove_file(selected).unwrap();
        assert!(find_agent_launch_binary(&entry, path).is_none());
        let fallback = select_agent_binary(&entry, Some((path, path)), find).unwrap();
        assert_eq!(
            version_for_binary(&entry, &fallback).as_deref(),
            Some("0.177.0")
        );

        // extra_commands 仅命中 search_path 而 runtime_path 另有旧版 codex 时，
        // 也应与 resolve_codex_launch_binary_in 一致优先选中 cx。
        let rt_dir = tempfile::tempdir().unwrap();
        let sp_dir = tempfile::tempdir().unwrap();
        let rt_codex = rt_dir.path().join("codex");
        let sp_cx = sp_dir.path().join("cx");
        std::fs::write(&rt_codex, "#!/bin/sh\necho 'codex-cli 0.177.0'\n").unwrap();
        std::fs::write(&sp_cx, "#!/bin/sh\necho 'codex-cli 0.177.2'\n").unwrap();
        make_executable(&rt_codex);
        make_executable(&sp_cx);
        let rt = rt_dir.path().to_str().unwrap();
        let sp = sp_dir.path().to_str().unwrap();
        let combined = format!("{rt}:{sp}");
        let search_selected = select_agent_binary(&entry, Some((rt, sp)), |cmd| {
            find_on_path_in(cmd, &combined)
        })
        .unwrap();
        assert_eq!(search_selected, sp_cx);
        assert_eq!(
            version_for_binary(&entry, &search_selected).as_deref(),
            Some("0.177.2")
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_codex_launch_binary_prefers_runtime_path_and_falls_back_to_search_path() {
        let _home = test_home_guard();
        let rt_dir = tempfile::tempdir().unwrap();
        let search_dir = tempfile::tempdir().unwrap();
        let rt_bin = rt_dir.path().join("codex");
        let search_bin = search_dir.path().join("codex");
        std::fs::write(&search_bin, "#!/bin/sh\necho 'codex-cli 0.177.0'\n").unwrap();
        make_executable(&search_bin);

        let mut entry = make_entry("codex", Some(r"(\d+\.\d+\.\d+)"));
        let rt = rt_dir.path().to_str().unwrap();
        let sp = search_dir.path().to_str().unwrap();

        // 1. runtime_path 没有时，回退到 search_path。
        assert_eq!(
            resolve_codex_launch_binary_in(&entry, rt, sp),
            CodexBinaryResolution::Found(search_bin.clone())
        );

        // 2. runtime_path 与 search_path 均有，优先 runtime_path。
        std::fs::write(&rt_bin, "#!/bin/sh\necho 'codex-cli 0.177.1'\n").unwrap();
        make_executable(&rt_bin);
        assert_eq!(
            resolve_codex_launch_binary_in(&entry, rt, sp),
            CodexBinaryResolution::Found(rt_bin.clone())
        );

        // 3. 遵循 extra_commands 覆盖的启动命令名。
        entry.extra_commands = vec!["cx".into()];
        let cx_search = search_dir.path().join("cx");
        std::fs::write(&cx_search, "#!/bin/sh\necho 'codex-cli 0.177.2'\n").unwrap();
        make_executable(&cx_search);
        assert_eq!(
            resolve_codex_launch_binary_in(&entry, rt, sp),
            CodexBinaryResolution::Found(cx_search)
        );
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn select_agent_binary_fails_closed_when_codex_is_blocked() {
        if std::env::var_os("KAYA_TEST_CODEX_SELECT_BLOCKED").is_none() {
            let home = tempfile::tempdir().unwrap();
            let blocked_dir = home.path().join(".kaya/bin");
            let safe_dir = home.path().join("safe-bin");
            std::fs::create_dir_all(&blocked_dir).unwrap();
            std::fs::create_dir_all(&safe_dir).unwrap();
            for dir in [&blocked_dir, &safe_dir] {
                let bin = dir.join("codex");
                std::fs::write(&bin, "#!/bin/sh\necho 'codex-cli 0.177.0'\n").unwrap();
                make_executable(&bin);
            }
            let test_path = format!("{}:{}", blocked_dir.display(), safe_dir.display());
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg(std::thread::current().name().unwrap())
                .env("HOME", home.path())
                .env("PATH", &test_path)
                .env("KAYA_TEST_CODEX_SELECT_BLOCKED", "1")
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "stdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            return;
        }

        let home = crate::pty::env::get_home_dir().unwrap();
        let blocked_dir = home.join(".kaya/bin");
        let safe_dir = home.join("safe-bin");
        let empty_dir = home.join("empty-rt");
        std::fs::create_dir_all(&empty_dir).unwrap();

        let blocked_then_safe = format!("{}:{}", blocked_dir.display(), safe_dir.display());
        let safe_only = safe_dir.to_str().unwrap();
        let empty_rt = empty_dir.to_str().unwrap();
        let mut codex = make_entry("codex", Some(r"(\d+\.\d+\.\d+)"));
        codex.id = "codex".into();

        // 1. runtime_path 首命中 ~/.kaya/bin/codex 被拦截时，绝不得回退到 find 闭包或 search_path 备用副本。
        assert_eq!(
            select_agent_binary(&codex, Some((&blocked_then_safe, safe_only)), |cmd| {
                panic!("codex runtime_path 被拦截时不得回退调用 find({cmd:?})")
            }),
            None
        );

        // 2. runtime_path 为空但 search_path 首命中被拦截时，同样 fail-closed 且不调用 find 闭包。
        assert_eq!(
            select_agent_binary(&codex, Some((empty_rt, &blocked_then_safe)), |cmd| {
                panic!("codex search_path 被拦截时不得回退调用 find({cmd:?})")
            }),
            None
        );

        // 3. extra_commands = ["cx"] 且 ~/.kaya/bin/cx 被拦截、外部 safe-bin/codex 存在时，
        //    select_agent_binary 同样 fail-closed 且不得回退到 safe-bin/codex。
        let blocked_cx_dir = home.join(".kaya/bin-cx");
        std::fs::create_dir_all(&blocked_cx_dir).unwrap();
        let blocked_cx = blocked_cx_dir.join("cx");
        std::fs::write(&blocked_cx, "#!/bin/sh\necho 'codex-cli 0.177.0'\n").unwrap();
        make_executable(&blocked_cx);
        let mut codex_override = make_entry("codex", Some(r"(\d+\.\d+\.\d+)"));
        codex_override.id = "codex".into();
        codex_override.extra_commands = vec!["cx".into()];
        assert_eq!(
            select_agent_binary(
                &codex_override,
                Some((blocked_cx_dir.to_str().unwrap(), safe_only)),
                |cmd| panic!("override cx 被拦截时不得回退调用 find({cmd:?})"),
            ),
            None
        );

        // 4. extra_commands = ["kaya-test-codex-missing-cx"] 缺失（resolve 返回 Missing，且用唯一名避免
        //    与宿主 /opt/homebrew/bin/cx 等冲突），但当前 PATH 首命中 ~/.kaya/bin/codex 被拦截时，
        //    find_agent_command_on_search_path / find_agent_bin / detect_agent_with 均须 fail-closed，
        //    不得绕到 safe-bin/codex。
        let mut codex_missing_override = make_entry("codex", Some(r"(\d+\.\d+\.\d+)"));
        codex_missing_override.id = "codex".into();
        codex_missing_override.extra_commands = vec!["kaya-test-codex-missing-cx".into()];
        assert_eq!(
            find_agent_command_on_search_path(&codex_missing_override, "codex"),
            None,
            "~/.kaya/bin/codex 被拦截时 find_agent_command_on_search_path 不得回退到外部副本"
        );
        assert_eq!(find_agent_bin(&codex_missing_override), None);
        let detected = detect_agent_with(&codex_missing_override, &[]);
        assert!(!detected.installed);
        assert_eq!(detected.version, None);
    }

    /// builtin 与 override 都命中时取 builtin(列表序 = 优先级,
    /// spec §7「两边都装时取先命中的(builtin 优先)」)。
    #[test]
    fn detect_prefers_builtin_when_both_hit() {
        let mut entry = make_entry("claude", None);
        entry.extra_commands = vec!["myclaude".into()];
        let seen = std::cell::RefCell::new(Vec::new());
        let result = detect_agent_with_lookup(&entry, &[], |name| {
            seen.borrow_mut().push(name.to_string());
            // 两个名字都「命中」,但 bin 不存在 → run_version None,
            // 仍能看出查找顺序与短路行为。
            Some(PathBuf::from("/nonexistent/bin"))
        });
        assert!(result.installed);
        assert_eq!(
            seen.into_inner(),
            vec!["claude".to_string()],
            "builtin 命中即短路,不再查 override 名"
        );
    }

    /// 全部名字都未命中 → 未安装(与现状一致);且无 app_bundle 回退时
    /// 不得误报。
    #[test]
    fn detect_all_names_miss_is_not_installed() {
        let mut entry = make_entry("claude", None);
        entry.extra_commands = vec!["myclaude".into(), "cl".into()];
        let queried = std::cell::RefCell::new(Vec::new());
        let result = detect_agent_with_lookup(&entry, &[], |name| {
            queried.borrow_mut().push(name.to_string());
            None
        });
        assert!(!result.installed);
        assert_eq!(result.version, None);
        // 三个名字(1 builtin + 2 override)都查过
        assert_eq!(
            queried.into_inner(),
            vec![
                "claude".to_string(),
                "myclaude".to_string(),
                "cl".to_string()
            ]
        );
    }

    #[test]
    fn app_bundle_exists_in_finds_app_dir() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!app_bundle_exists_in(
            "Example GUI App",
            &[dir.path().to_path_buf()]
        ));
        std::fs::create_dir(dir.path().join("Example GUI App.app")).unwrap();
        assert!(app_bundle_exists_in(
            "Example GUI App",
            &[dir.path().to_path_buf()]
        ));
    }

    // === 应用束版本读取(2026-08-21:GUI 应用此前一律「版本未知」)===

    const FAKE_PLIST_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
    <key>CFBundleShortVersionString</key>
    <string>3.20.0</string>
</dict>
</plist>
"#;

    #[test]
    fn app_bundle_version_reads_xml_plist() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("Info.plist");
        std::fs::write(&plist, FAKE_PLIST_XML).unwrap();
        assert_eq!(app_bundle_version(&plist), Some("3.20.0".into()));
        // 缺字段 / 空文件 → None
        let missing_key = dir.path().join("no-key.plist");
        std::fs::write(&missing_key, "<plist><dict/></plist>").unwrap();
        assert_eq!(app_bundle_version(&missing_key), None);
        let empty = dir.path().join("empty-version.plist");
        std::fs::write(
            &empty,
            "<key>CFBundleShortVersionString</key>\n<string></string>",
        )
        .unwrap();
        assert_eq!(app_bundle_version(&empty), None);
        // 文件不存在 → None(不 panic)
        assert_eq!(app_bundle_version(&dir.path().join("nope.plist")), None);
    }

    #[test]
    fn detect_agent_with_reads_version_from_info_plist() {
        let _home = test_home_guard();
        let mut entry = make_entry("kaya-definitely-not-a-real-binary-xyz", None);
        entry.detect.app_bundle = Some("Fake App".into());
        let dir = tempfile::tempdir().unwrap();
        let contents = dir.path().join("Fake App.app/Contents");
        std::fs::create_dir_all(&contents).unwrap();
        std::fs::write(contents.join("Info.plist"), FAKE_PLIST_XML).unwrap();
        let result = detect_agent_with(&entry, &[dir.path().to_path_buf()]);
        assert!(result.installed);
        assert_eq!(result.version.as_deref(), Some("3.20.0"));
    }

    #[test]
    fn detect_agent_falls_back_to_app_bundle() {
        let _home = test_home_guard();
        // PATH 里找不到命令,但应用束存在 → installed(无版本号)。
        let mut entry = make_entry("kaya-definitely-not-a-real-binary-xyz", None);
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("Fake App.app")).unwrap();
        entry.detect.app_bundle = Some("Fake App".into());
        let result = detect_agent_with(&entry, &[dir.path().to_path_buf()]);
        assert!(result.installed);
        assert_eq!(result.version, None);
        // 应用束不存在 → 未安装
        let missing = tempfile::tempdir().unwrap();
        assert!(!detect_agent_with(&entry, &[missing.path().to_path_buf()]).installed);
    }

    /// 同 detect_agent_installed_with_version:依赖 /bin/echo 真实探测,
    /// Windows 上 detect fail-closed,`#[cfg(unix)]` 门控(2026-08-25)。
    #[cfg(unix)]
    #[test]
    fn detect_agent_installed_version_unknown_when_regex_misses() {
        let _home = test_home_guard();
        let entry = make_entry("echo", Some(r"version-is-(\d+)"));
        let mut entry = entry;
        entry.detect.version_args = vec!["hello".into()];
        let result = detect_agent(&entry);
        assert!(result.installed);
        assert_eq!(result.version, None);
    }

    // === 并行探测(2026-08-21:agents_list 串行 --version 白屏 5s+ 事故)===

    /// 同上:fixture 依赖 /bin/echo 被探测为「已装」,Windows 上 detect
    /// fail-closed 导致前后期望不一致,`#[cfg(unix)]` 门控(2026-08-25)。
    #[cfg(unix)]
    #[test]
    fn detect_all_parallel_preserves_input_order() {
        let _home = test_home_guard();
        let mut first = make_entry("echo", Some(r"(\d+\.\d+\.\d+)"));
        first.detect.version_args = vec!["1.0.0".into()];
        let missing = make_entry("kaya-definitely-not-a-real-binary-xyz", None);
        let mut third = make_entry("echo", Some(r"(\d+\.\d+\.\d+)"));
        third.detect.version_args = vec!["3.0.0".into()];
        let out = detect_all_parallel(&[first, missing, third]);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].version.as_deref(), Some("1.0.0"));
        assert!(!out[1].installed);
        assert_eq!(out[2].version.as_deref(), Some("3.0.0"));
    }

    #[cfg(unix)]
    #[test]
    fn run_version_times_out_and_kills_hanging_process() {
        let _home = test_home_guard();
        let start = std::time::Instant::now();
        let result = run_version(
            Path::new("/bin/sh"),
            &["-c".to_string(), "/bin/sleep 5".to_string()],
            Duration::from_millis(500),
        );
        let elapsed = start.elapsed();
        assert_eq!(result, None);
        assert!(
            elapsed < Duration::from_secs(3),
            "timeout should return well under 3s, got {elapsed:?}"
        );
    }

    /// 大输出回归(2026-09-12):`codex debug models --bundled` 输出 ~500KB,
    /// 远超 pipe buffer(实测 macOS 64KB)。旧实现轮询期间不读 stdout →
    /// 子进程写满管道即阻塞 → 一路等到 15s 超时被 kill → 丢成 None
    /// (codex 模型 catalog 因此从未刷新,用户侧表现为「配了模型但 codex
    /// 找不到」)。修法是读线程并发 drain,让「边读边等」成立。
    #[cfg(unix)]
    #[test]
    fn run_version_drains_stdout_larger_than_pipe_buffer() {
        let _home = test_home_guard();
        // 20000 行 × 64B ≈ 1.28MB,足以打满任何平台的 pipe buffer。
        let start = std::time::Instant::now();
        let out = run_version(
            Path::new("/bin/sh"),
            &[
                "-c".to_string(),
                "i=0; while [ $i -lt 20000 ]; do printf '%063d\\n' \"$i\"; i=$((i+1)); done"
                    .to_string(),
            ],
            Duration::from_secs(5),
        )
        .expect("大输出必须边读边等,不能死锁到超时");
        assert!(
            out.len() > 1_000_000,
            "必须拿到完整输出,got {} bytes",
            out.len()
        );
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "必须在超时前正常结束,got {:?}",
            start.elapsed()
        );
    }

    /// stderr 同样是 piped,同样能打满管道 —— 只 drain stdout 会漏。
    #[cfg(unix)]
    #[test]
    fn run_version_drains_stderr_larger_than_pipe_buffer() {
        let _home = test_home_guard();
        let out = run_version(
            Path::new("/bin/sh"),
            &[
                "-c".to_string(),
                "i=0; while [ $i -lt 20000 ]; do printf '%063d\\n' \"$i\" >&2; i=$((i+1)); done"
                    .to_string(),
            ],
            Duration::from_secs(5),
        )
        .expect("stderr 大输出同样必须边读边等");
        assert!(
            out.len() > 1_000_000,
            "必须拿到完整 stderr,got {} bytes",
            out.len()
        );
    }

    // === 搜索 PATH 补全(2026-08-20,GUI launchd PATH 残缺事故)===

    #[test]
    fn merge_path_entries_dedupes_and_skips_empty() {
        let merged = merge_path_entries(&["/a:/b", "/b:/c", "", "/a::/d"], ':');
        assert_eq!(merged, vec!["/a", "/b", "/c", "/d"]);
    }

    #[test]
    fn well_known_candidates_covers_home_dirs_and_brew() {
        let home = Path::new("/tmp/fake-home");
        let cands = well_known_candidates(home);
        assert!(cands.contains(&PathBuf::from("/opt/homebrew/bin")));
        assert!(cands.contains(&PathBuf::from("/usr/local/bin")));
        assert!(cands.contains(&home.join(".local/bin")));
        assert!(cands.contains(&home.join(".kimi-code/bin")));
        // 空 home 不产出 ~ 相对目录(防 HOME 未设时 join 出相对路径)。
        // Windows CI 修复(2026-08-25):is_absolute 断言只在 Unix 成立
        // —— well-known 候选是 Unix 形态字面量(/opt/homebrew/bin 等),
        // 在 Windows 上按定义不是绝对路径(无盘符),而 Windows 的
        // detect 搜索本就 fail-closed 不消费这批目录。
        #[cfg(not(windows))]
        assert!(well_known_candidates(Path::new(""))
            .iter()
            .all(|p| p.is_absolute()));
    }

    #[test]
    fn existing_dirs_filters_to_real_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, "x").unwrap();
        let missing = dir.path().join("missing");
        // 只有真实目录保留;普通文件与不存在的路径都被滤掉
        let out = existing_dirs(vec![real.clone(), file, missing]);
        assert_eq!(out, vec![real]);
    }

    #[test]
    fn nvm_latest_bin_picks_highest_semver_with_bin() {
        let dir = tempfile::tempdir().unwrap();
        let versions = dir.path().join("versions/node");
        // 高版本但没 bin/(残缺安装)要被跳过
        std::fs::create_dir_all(versions.join("v99.0.0")).unwrap();
        std::fs::create_dir_all(versions.join("v22.16.0/bin")).unwrap();
        std::fs::create_dir_all(versions.join("v20.9.0/bin")).unwrap();
        std::fs::create_dir_all(versions.join("not-a-version/bin")).unwrap();
        assert_eq!(
            nvm_latest_bin(&versions),
            Some(versions.join("v22.16.0/bin"))
        );
        // 目录不存在 → None(不 panic)
        assert_eq!(nvm_latest_bin(&dir.path().join("nope")), None);
    }

    #[test]
    fn parse_nvm_version_strict_three_segments() {
        assert_eq!(parse_nvm_version("v22.16.0"), Some((22, 16, 0)));
        assert_eq!(parse_nvm_version("22.16.0"), None); // 必须带 v 前缀
        assert_eq!(parse_nvm_version("v22.16"), None); // 必须三段
        assert_eq!(parse_nvm_version("v22.16.x"), None);
        assert_eq!(parse_nvm_version("v22.16.0.1"), None); // 第 4 段也拒(review M2)
    }

    /// augmented_path_with 的合并结果是 `:` join 的 Unix PATH 形态;
    /// Windows 上 tempdir 路径自带盘符冒号(`C:\...`),按 `:` 拆开
    /// 后位置断言不成立(Windows 的 detect 搜索 fail-closed,不消费
    /// 这个合并结果)。`#[cfg(unix)]` 门控(2026-08-25)。
    #[cfg(unix)]
    #[test]
    fn augmented_path_with_orders_login_then_process_then_wellknown() {
        let home = tempfile::tempdir().unwrap();
        let local_bin = home.path().join(".local/bin");
        std::fs::create_dir_all(&local_bin).unwrap();
        let merged = augmented_path_with(
            Some("/login/a:/login/b"),
            "/login/b:/proc/c",
            home.path(),
            &[],
            ':',
        );
        let parts: Vec<&str> = merged.split(':').collect();
        // 登录 PATH 优先,进程 PATH 次之,跨来源去重(/login/b 只出现一次)
        assert_eq!(&parts[..3], &["/login/a", "/login/b", "/proc/c"]);
        assert_eq!(
            parts.iter().filter(|p| **p == "/login/b").count(),
            1,
            "dedupe across sources: {merged}"
        );
        // well-known 里实际存在的目录被追加在最后一段区域
        let local = local_bin.to_string_lossy().into_owned();
        let pos_local = parts.iter().position(|p| *p == local).unwrap();
        assert!(pos_local >= 3, "well-known dir appended after: {merged}");
    }

    #[test]
    fn augmented_path_with_survives_missing_login_path() {
        // boot 捕获失败(OnceLock 为空)→ 进程 PATH + well-known 兜底
        let home = tempfile::tempdir().unwrap();
        let merged = augmented_path_with(None, "/proc/only", home.path(), &[], ':');
        assert!(merged.starts_with("/proc/only"), "got: {merged}");
    }

    #[test]
    fn runtime_path_prefers_non_empty_login_snapshot() {
        // 运行时 PATH = 新 tab / 登录环境实际用的 PATH(Agents 面板「运行时
        // 可见性」判定用它):非空快照优先,快照缺失/空串回退进程 PATH。
        // 与 augmented_path 的**搜索**路径刻意不同 —— 后者额外含 well-known
        // 与全部 nvm 版本 bin,故意更宽。
        assert_eq!(
            runtime_path_from(Some("/nvm/v24/bin:/usr/bin"), "/proc/only"),
            "/nvm/v24/bin:/usr/bin"
        );
        assert_eq!(runtime_path_from(Some(""), "/proc/only"), "/proc/only");
        assert_eq!(runtime_path_from(None, "/proc/only"), "/proc/only");
    }

    /// 同上(`:`-join Unix PATH 形态 + Windows tempdir 盘符冒号),
    /// `#[cfg(unix)]` 门控(2026-08-25)。
    #[cfg(unix)]
    #[test]
    fn augmented_path_with_skips_wellknown_already_in_merged() {
        // well-known 目录若已出现在登录/进程 PATH 里,不得重复追加
        // (review M8:这个分支此前没有任何测试踩到)。
        let home = tempfile::tempdir().unwrap();
        let local_bin = home.path().join(".local/bin");
        std::fs::create_dir_all(&local_bin).unwrap();
        let local = local_bin.to_string_lossy().into_owned();
        let merged = augmented_path_with(
            Some(&format!("{local}:/login/a")),
            "/proc/c",
            home.path(),
            &[],
            ':',
        );
        assert_eq!(
            merged.split(':').filter(|p| *p == local).count(),
            1,
            "well-known 目录已在合并结果里时必须跳过追加: {merged}"
        );
        assert!(
            merged.starts_with(&format!("{local}:/login/a")),
            "登录 PATH 顺序不受影响: {merged}"
        );
    }

    // === npm 同目录查找 / 包归属(2026-08-21,update 选错 npm 事故)===

    #[cfg(unix)]
    fn make_executable(p: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn sibling_command_finds_executable_beside_bin() {
        let _home = test_home_guard();
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let claude = bin_dir.join("claude");
        let npm = bin_dir.join("npm");
        std::fs::write(&claude, "#!/bin/sh\n").unwrap();
        std::fs::write(&npm, "#!/bin/sh\n").unwrap();
        make_executable(&claude);
        make_executable(&npm);
        assert_eq!(sibling_command(&claude, "npm"), Some(npm));
        // 不存在 / 无执行位 → None
        assert_eq!(sibling_command(&claude, "npx"), None);
        let noexec = bin_dir.join("noexec");
        std::fs::write(&noexec, "x").unwrap();
        assert_eq!(sibling_command(&claude, "noexec"), None);
    }

    // fixture 是 Unix 布局(prefix/lib/node_modules);Windows 布局由
    // 下方 npm_owns_package_windows_layout(显式 flavor 纯函数)覆盖。
    #[cfg(unix)]
    #[test]
    fn npm_owns_package_checks_global_modules_dir() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = dir.path().join("v22.16.0");
        let npm = prefix.join("bin/npm");
        // scoped 包:@anthropic-ai/claude-code → lib/node_modules/@anthropic-ai/claude-code
        std::fs::create_dir_all(prefix.join("lib/node_modules/@anthropic-ai/claude-code")).unwrap();
        assert!(npm_owns_package(&npm, "@anthropic-ai/claude-code"));
        assert!(!npm_owns_package(&npm, "@anthropic-ai/other"));
        assert!(!npm_owns_package(&npm, "kimi-code"));
        // 非 scoped 包
        std::fs::create_dir_all(prefix.join("lib/node_modules/kimi-code")).unwrap();
        assert!(npm_owns_package(&npm, "kimi-code"));
        // bin 相对布局不存在 → false(不 panic)
        assert!(!npm_owns_package(Path::new("/nonexistent/bin/npm"), "x"));
    }

    // ─── npm 布局/归属 Windows 变体(W3.2,2026-08-25)——

    #[test]
    fn npm_owns_package_windows_layout() {
        // Windows:npm.cmd 在 prefix 根,全局包在 <prefix>/node_modules/<pkg>
        let dir = tempfile::tempdir().unwrap();
        let prefix = dir.path().join("nodejs");
        std::fs::create_dir_all(prefix.join("node_modules/@anthropic-ai/claude-code")).unwrap();
        std::fs::write(prefix.join("npm.cmd"), "@echo off\n").unwrap();
        assert!(npm_owns_package_flavor(
            true,
            &prefix.join("npm.cmd"),
            "@anthropic-ai/claude-code"
        ));
        assert!(!npm_owns_package_flavor(
            true,
            &prefix.join("npm.cmd"),
            "other-pkg"
        ));
    }

    #[test]
    fn sibling_command_windows_finds_cmd_shim() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("claude.cmd"), "x").unwrap();
        std::fs::write(dir.path().join("npm.cmd"), "x").unwrap();
        assert_eq!(
            sibling_command_flavor(true, &dir.path().join("claude.cmd"), "npm"),
            Some(dir.path().join("npm.cmd"))
        );
    }

    #[test]
    fn brew_owns_package_checks_caskroom_or_cellar() {
        let dir = tempfile::tempdir().unwrap();
        let brew = dir.path().join("bin/brew");
        // cask:<prefix>/Caskroom/some-cask
        std::fs::create_dir_all(dir.path().join("Caskroom/some-cask")).unwrap();
        assert!(brew_owns_package(&brew, "some-cask", true));
        assert!(!brew_owns_package(&brew, "other-cask", true));
        // formula:<prefix>/Cellar/wget
        std::fs::create_dir_all(dir.path().join("Cellar/wget")).unwrap();
        assert!(brew_owns_package(&brew, "wget", false));
        // cask 装在 Caskroom,查 Cellar 必须为 false(反之亦然)
        assert!(!brew_owns_package(&brew, "some-cask", false));
        // 名字为空 → false;布局缺失 → false(不 panic)
        assert!(!brew_owns_package(&brew, "", true));
        assert!(!brew_owns_package(
            Path::new("/nonexistent/bin/brew"),
            "x",
            true
        ));
    }

    #[cfg(unix)]
    #[test]
    fn brew_owns_package_resolves_symlinked_brew_bin() {
        // review 2026-08-21:brew 经符号链接进 PATH 时必须解析到真实
        // 前缀再查 Caskroom,否则归属误判 false。
        let real = tempfile::tempdir().unwrap();
        let real_brew = real.path().join("opt/homebrew/bin/brew");
        std::fs::create_dir_all(real.path().join("opt/homebrew/Caskroom/some-cask")).unwrap();
        std::fs::create_dir_all(real.path().join("opt/homebrew/bin")).unwrap();
        std::fs::write(&real_brew, "#!/bin/sh\n").unwrap();
        let link_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(link_dir.path().join("bin")).unwrap();
        let linked_brew = link_dir.path().join("bin/brew");
        std::os::unix::fs::symlink(&real_brew, &linked_brew).unwrap();
        assert!(brew_owns_package(&linked_brew, "some-cask", true));
    }

    #[cfg(unix)]
    #[test]
    fn brew_owns_package_handles_intel_homebrew_layout() {
        // 2026-08-21 二次事故:Intel 版 Homebrew 的 /usr/local/bin/brew 是
        // 指向 <prefix>/Homebrew/bin/brew 的软链 —— 只按 canonicalize 推导
        // 会得到 /usr/local/Homebrew,Caskroom 却在 /usr/local/Caskroom。
        // 裸路径与解析路径两个候选 prefix 必须都查。
        let dir = tempfile::tempdir().unwrap();
        let real_brew = dir.path().join("Homebrew/bin/brew");
        std::fs::create_dir_all(dir.path().join("Caskroom/some-cask")).unwrap();
        std::fs::create_dir_all(dir.path().join("Homebrew/bin")).unwrap();
        std::fs::write(&real_brew, "#!/bin/sh\n").unwrap();
        let linked = dir.path().join("bin/brew");
        std::fs::create_dir_all(dir.path().join("bin")).unwrap();
        std::os::unix::fs::symlink(&real_brew, &linked).unwrap();
        assert!(brew_owns_package(&linked, "some-cask", true));
        // Cellar 同理(裸路径候选命中)
        std::fs::create_dir_all(dir.path().join("Cellar/wget")).unwrap();
        assert!(brew_owns_package(&linked, "wget", false));
    }

    // === nvm default alias 优先(2026-08-21)===

    #[test]
    fn nvm_preferred_bin_uses_default_alias_over_higher_semver() {
        let dir = tempfile::tempdir().unwrap();
        let nvm = dir.path().to_path_buf();
        std::fs::create_dir_all(nvm.join("versions/node/v22.16.0/bin")).unwrap();
        std::fs::create_dir_all(nvm.join("versions/node/v24.11.0/bin")).unwrap();
        std::fs::create_dir_all(nvm.join("alias")).unwrap();
        std::fs::write(nvm.join("alias/default"), "v22.16.0\n").unwrap();
        // default alias 是用户「在用的版本」,优先于 semver 最大
        assert_eq!(
            nvm_preferred_bin(&nvm),
            Some(nvm.join("versions/node/v22.16.0/bin"))
        );
    }

    #[test]
    fn nvm_preferred_bin_falls_back_to_latest_when_alias_unusable() {
        let dir = tempfile::tempdir().unwrap();
        let nvm = dir.path().to_path_buf();
        std::fs::create_dir_all(nvm.join("versions/node/v22.16.0/bin")).unwrap();
        std::fs::create_dir_all(nvm.join("versions/node/v24.11.0/bin")).unwrap();
        // 无 alias 文件 → 退回 semver 最大
        assert_eq!(
            nvm_preferred_bin(&nvm),
            Some(nvm.join("versions/node/v24.11.0/bin"))
        );
        // alias 指向不存在的版本 / 非版本内容(lts/*)→ 同样退回
        std::fs::create_dir_all(nvm.join("alias")).unwrap();
        std::fs::write(nvm.join("alias/default"), "lts/*").unwrap();
        assert_eq!(
            nvm_preferred_bin(&nvm),
            Some(nvm.join("versions/node/v24.11.0/bin"))
        );
        std::fs::write(nvm.join("alias/default"), "v99.0.0").unwrap();
        assert_eq!(
            nvm_preferred_bin(&nvm),
            Some(nvm.join("versions/node/v24.11.0/bin"))
        );
    }

    #[test]
    fn nvm_preferred_bin_accepts_alias_without_v_prefix() {
        // nvm alias 文件也可能是 "22.16.0"(不带 v)—— 代码明确容忍,
        // 锁住这个分支防回归。
        let dir = tempfile::tempdir().unwrap();
        let nvm = dir.path().to_path_buf();
        std::fs::create_dir_all(nvm.join("versions/node/v22.16.0/bin")).unwrap();
        std::fs::create_dir_all(nvm.join("versions/node/v24.11.0/bin")).unwrap();
        std::fs::create_dir_all(nvm.join("alias")).unwrap();
        std::fs::write(nvm.join("alias/default"), "22.16.0\n").unwrap();
        assert_eq!(
            nvm_preferred_bin(&nvm),
            Some(nvm.join("versions/node/v22.16.0/bin"))
        );
    }

    // === nvm 多版本兜底候选(2026-09-09)===

    #[test]
    fn nvm_candidate_bins_preferred_first_then_desc() {
        let dir = tempfile::tempdir().unwrap();
        let nvm = dir.path().to_path_buf();
        std::fs::create_dir_all(nvm.join("versions/node/v22.16.0/bin")).unwrap();
        std::fs::create_dir_all(nvm.join("versions/node/v24.11.0/bin")).unwrap();
        std::fs::create_dir_all(nvm.join("versions/node/v24.20.0/bin")).unwrap();
        std::fs::create_dir_all(nvm.join("alias")).unwrap();
        std::fs::write(nvm.join("alias/default"), "v24.20.0\n").unwrap();
        // preferred 在前,其余按 semver 降序,不重复 preferred
        assert_eq!(
            nvm_candidate_bins(&nvm),
            vec![
                nvm.join("versions/node/v24.20.0/bin"),
                nvm.join("versions/node/v24.11.0/bin"),
                nvm.join("versions/node/v22.16.0/bin"),
            ]
        );
    }

    #[test]
    fn nvm_candidate_bins_alias_node_content_falls_back_but_keeps_older() {
        // 真机形态(2026-09-09 live 套件抓到):alias/default 内容是
        // "node"(nvm 的 latest 语义,非版本号)→ preferred 退回 semver
        // 最大;CLI 只装在旧版本(v22.16.0)时,旧版本 bin 必须在候选里。
        let dir = tempfile::tempdir().unwrap();
        let nvm = dir.path().to_path_buf();
        std::fs::create_dir_all(nvm.join("versions/node/v22.16.0/bin")).unwrap();
        std::fs::create_dir_all(nvm.join("versions/node/v24.20.0/bin")).unwrap();
        std::fs::create_dir_all(nvm.join("alias")).unwrap();
        std::fs::write(nvm.join("alias/default"), "node\n").unwrap();
        let bins = nvm_candidate_bins(&nvm);
        assert_eq!(bins[0], nvm.join("versions/node/v24.20.0/bin"));
        assert!(
            bins.contains(&nvm.join("versions/node/v22.16.0/bin")),
            "旧版本 bin 必须保留在候选里: {bins:?}"
        );
    }

    #[test]
    fn nvm_candidate_bins_empty_when_no_versions() {
        let dir = tempfile::tempdir().unwrap();
        assert!(nvm_candidate_bins(dir.path()).is_empty());
    }

    /// Source tripwire(round-115 include_str! 模式,同 pty_tauri.rs 的
    /// `boot_path_calls_set_inherited_env`):新增的纯函数测试只锁
    /// 合成逻辑本身,`detect_agent_installed_with_version` 等全局测试
    /// 在 dev 机器上无论 `find_on_path` 的 wiring 是否正确都绿 ——
    /// 若有人把它改回裸 `env::var("PATH")`,launchd PATH 事故会静默
    /// 回归(review M3)。锁「真实(非注释)的 find_on_path →
    /// augmented_path() 调用」。
    // === npm 全局 prefix 动态发现(W3.4,2026-08-28,自定义 prefix 不在
    // 注册表 PATH →「装完 detect 不到」事故)===

    #[test]
    fn read_global_prefix_requires_an_absolute_path() {
        let prefix = if cfg!(windows) {
            "C:\\Tools\\npm-global"
        } else {
            "/test/prefix"
        };
        let text = format!("\n npm message\n {prefix} \n\n");
        assert_eq!(
            read_global_prefix(text.as_bytes()),
            Some(PathBuf::from(prefix))
        );
        assert_eq!(read_global_prefix(&b""[..]), None);
        assert_eq!(read_global_prefix(&b"  \n\nrelative/path\n"[..]), None);
    }

    #[cfg(unix)]
    #[test]
    fn package_prefix_requires_successful_exit_and_reads_stdout_within_the_deadline() {
        use std::os::unix::fs::PermissionsExt;

        let _home = test_home_guard();
        let dir = tempfile::tempdir().unwrap();
        let wrapper = dir.path().join("package-manager");
        let write_wrapper = |body: &str| {
            std::fs::write(&wrapper, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        write_wrapper("printf '/test/prefix\\n'");
        let fixture_output = Command::new(&wrapper).arg("--prefix").output().unwrap();
        assert!(fixture_output.status.success());
        assert_eq!(fixture_output.stdout, b"/test/prefix\n");
        assert_eq!(
            brew_prefix_with(&wrapper, "/usr/bin:/bin", Duration::from_secs(5)),
            Some(PathBuf::from("/test/prefix"))
        );
        write_wrapper("printf '/test/prefix\\n'; exit 2");
        assert_eq!(
            brew_prefix_with(&wrapper, "/usr/bin:/bin", Duration::from_secs(5)),
            None
        );
        assert_eq!(
            npm_prefix_with(&wrapper, "/usr/bin:/bin", Duration::from_secs(5)),
            None
        );

        // 后台命令持有写端时，完整行可以交付，缺少换行的部分输出仍受限时。
        write_wrapper("/bin/sleep 5 &\nprintf '/test/prefix\\n'");
        assert_eq!(
            brew_prefix_with(&wrapper, "/usr/bin:/bin", Duration::from_secs(2)),
            Some(PathBuf::from("/test/prefix"))
        );
        write_wrapper("/bin/sleep 2 &\nprintf '/test/prefix'");
        assert_eq!(
            brew_prefix_with(&wrapper, "/usr/bin:/bin", Duration::from_millis(200)),
            None
        );
    }

    #[test]
    fn windows_npm_roaming_dir_prefers_appdata_env() {
        let home = Path::new(r"C:\Users\x");
        // APPDATA env 优先(漫游/域账号下与 USERPROFILE 分叉)
        assert_eq!(
            windows_npm_roaming_dir(home, Some(r"D:\Roaming")),
            Some(PathBuf::from(r"D:\Roaming").join("npm"))
        );
        // env 缺失 / 空白 → 回退 home 拼接
        assert_eq!(
            windows_npm_roaming_dir(home, None),
            Some(home.join("AppData/Roaming/npm"))
        );
        assert_eq!(
            windows_npm_roaming_dir(home, Some("  ")),
            Some(home.join("AppData/Roaming/npm"))
        );
        // env 缺失且 home 为空 → None(不产出相对路径)
        assert_eq!(windows_npm_roaming_dir(Path::new(""), None), None);
    }

    /// 端到端:fake npm 脚本应被 `npm prefix -g` 捕获。cfg(unix):
    /// fixture 是 sh 脚本 + 执行位,Windows 形态(npm.cmd)由
    /// parse/路径纯函数覆盖。
    #[cfg(unix)]
    #[test]
    fn npm_prefix_with_captures_prefix_from_fake_npm() {
        let _home = test_home_guard();
        let dir = tempfile::tempdir().unwrap();
        let npm = dir.path().join("npm");
        std::fs::write(&npm, "#!/bin/sh\necho /fake/npm-global\n").unwrap();
        make_executable(&npm);
        // 预算刻意给得远大于需要(这里只断言「脚本输出被捕获」):全量
        // cargo test 并发 spawn 大量进程时,2s 的墙钟预算实测会假失败
        // (2026-09-10 全量跑出现一次,单跑必过)—— 超时语义由下面的
        // npm_prefix_with_times_out_on_hanging_npm 专门锁死,不靠这条。
        assert_eq!(
            npm_prefix_with(&npm, "/usr/bin:/bin", Duration::from_secs(30)),
            Some(PathBuf::from("/fake/npm-global"))
        );
        // npm 不可执行 → None(不 panic)
        assert_eq!(
            npm_prefix_with(
                Path::new("/nonexistent/npm"),
                "/usr/bin",
                Duration::from_secs(1)
            ),
            None
        );
    }

    /// 挂死的 npm 必须按超时返回 None 且进程被 kill(面板刷新链路
    /// 不能被一个卡住的 npm 拖死)。
    #[cfg(unix)]
    #[test]
    fn npm_prefix_with_times_out_on_hanging_npm() {
        let _home = test_home_guard();
        let dir = tempfile::tempdir().unwrap();
        let npm = dir.path().join("npm");
        std::fs::write(&npm, "#!/bin/sh\nsleep 5\n").unwrap();
        make_executable(&npm);
        let start = std::time::Instant::now();
        let out = npm_prefix_with(&npm, "/usr/bin:/bin", Duration::from_millis(300));
        assert_eq!(out, None);
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "超时路径应远快于 3s: {:?}",
            start.elapsed()
        );
    }

    /// 非 Windows 恒 None(Unix 布局 prefix 推导成熟,动态发现是
    /// Windows 定制 prefix 事故的修复);且进程级缓存二次调用同值。
    #[cfg(not(windows))]
    #[test]
    fn npm_global_prefix_is_none_off_windows() {
        assert_eq!(npm_global_prefix(), None);
        assert_eq!(npm_global_prefix(), None);
    }

    /// W3.4 tripwire(同 find_on_path_uses_augmented_path 的
    /// include_str! 模式):augmented_path 必须把动态 npm prefix 纳入
    /// 搜索集,否则「装完 detect 不到」静默回归。搜索范围限定在
    /// augmented_path 函数体内 —— 避免匹配到本测试自身的字符串字面量
    /// (项目里同类 tripwire 的自匹配缺陷,这里规避)。
    #[test]
    fn augmented_path_includes_dynamic_npm_prefix() {
        let src = include_str!("detect.rs");
        let start = src
            .find("pub fn augmented_path() -> String {")
            .expect("augmented_path not found");
        let end = src[start..]
            .find("fn augmented_path_with(")
            .map(|o| start + o)
            .expect("augmented_path_with not found");
        let body = &src[start..end];
        assert!(
            body.contains("npm_global_prefix()"),
            "augmented_path must merge npm_global_prefix() into the search set — \
             without it an agent installed into a custom npm prefix (absent from \
             the registry PATH) stays undetectable and the W3.4 regression returns"
        );
    }

    #[test]
    fn find_on_path_uses_augmented_path() {
        let src = include_str!("detect.rs");
        let has_call = src.lines().any(|l| {
            let t = l.trim_start();
            !t.starts_with("//") && t.contains("find_on_path_in(command, &augmented_path())")
        });
        assert!(
            has_call,
            "find_on_path must search the augmented path (login-shell snapshot + \
             well-known dirs) — without it a GUI-launched kaya can't detect \
             nvm/brew-installed agents and the launchd-PATH regression returns"
        );
    }

    // ─── windows_child_path_with(2026-09-07 env 三端一致性 P1)────────────
    //
    // Windows 子进程 PATH 合成单点的纯函数核心,macOS host 可测。
    // 语义 = 三端现状的并集收敛:快照 primary(run_shell 既有)+ 注册表
    // extras(run_shell/PTY 既有)+ npm 动态 prefix(PTY/detect 既有,
    // run_shell 此前缺)。

    #[test]
    fn windows_child_path_with_merges_snapshot_registry_and_prefix_in_order() {
        // 快照在前(用户配置优先,review round-3 语义)→ 注册表 extras
        // 追加(大小写不敏感去重)→ npm prefix 追加。SystemRoot 给
        // None:保底段的行为由 ensure_system_dirs 专项测试锁。
        let merged = windows_child_path_with(
            Some(r"C:\Users\a\.nvm\bin;C:\TOOLS"),
            Some(r"C:\Windows;C:\tools"),
            Some(r"C:\Users\a\AppData\Roaming\npm"),
            None,
        )
        .expect("registry present → Some");
        assert_eq!(
            merged,
            r"C:\Users\a\.nvm\bin;C:\TOOLS;C:\Windows;C:\Users\a\AppData\Roaming\npm"
        );
    }

    #[test]
    fn windows_child_path_with_requires_registry() {
        // 注册表读不到时一律 None —— 调用方回落既有快照/父进程继承路径
        // (run_shell 的 env_snapshot 逐键注入、PTY 的 apply_inherited_env),
        // 绝不用「只有 npm prefix」的 PATH 覆盖子进程(那会把 PATH 清成
        // 单目录,比回落更糟)。
        assert_eq!(
            windows_child_path_with(Some(r"C:\A"), None, Some(r"C:\B"), Some(r"C:\Windows")),
            None
        );
        assert_eq!(windows_child_path_with(None, None, None, None), None);
        // 键存在但内容为空与读不到同义(non_empty_merged_path 同款出口判定)。
        assert_eq!(
            windows_child_path_with(None, Some(""), Some(r"C:\B"), None),
            None
        );
    }

    #[test]
    fn windows_child_path_with_no_snapshot_uses_registry_as_base() {
        assert_eq!(
            windows_child_path_with(None, Some(r"C:\Windows"), None, None).as_deref(),
            Some(r"C:\Windows")
        );
        // 快照空串与缺失同义。
        assert_eq!(
            windows_child_path_with(Some(""), Some(r"C:\Windows"), None, None).as_deref(),
            Some(r"C:\Windows")
        );
    }

    #[test]
    fn windows_child_path_with_no_prefix_keeps_snapshot_registry_merge() {
        assert_eq!(
            windows_child_path_with(Some(r"C:\A"), Some(r"C:\Windows"), None, None).as_deref(),
            Some(r"C:\A;C:\Windows")
        );
    }

    #[test]
    fn windows_child_path_with_no_snapshot_merges_registry_and_prefix() {
        // review C1 补真值表:(None, Some, Some) —— 快照 PATH 缺失时
        // 注册表为 base、npm prefix 追加。这正是「快照查找大小写敏感
        // 落空」(review D1)会退化进入的分支,必须有行为锁。
        assert_eq!(
            windows_child_path_with(None, Some(r"C:\Windows"), Some(r"C:\npm"), None).as_deref(),
            Some(r"C:\Windows;C:\npm")
        );
    }

    // ─── ensure_system_dirs System32 保底(2026-10-10)──────────────────

    #[test]
    fn ensure_system_dirs_appends_system32_when_missing() {
        assert_eq!(
            ensure_system_dirs(r"C:\tools".to_string(), Some(r"C:\Windows")),
            r"C:\tools;C:\Windows\System32"
        );
    }

    #[test]
    fn ensure_system_dirs_case_insensitive_no_duplicate() {
        // 已有(任意大小写、可带结尾反斜杠)→ 原样返回,不重复追加。
        assert_eq!(
            ensure_system_dirs(
                r"c:\WINDOWS\system32;C:\tools".to_string(),
                Some(r"C:\Windows")
            ),
            r"c:\WINDOWS\system32;C:\tools"
        );
        assert_eq!(
            ensure_system_dirs(r"C:\Windows\System32\".to_string(), Some(r"C:\Windows")),
            r"C:\Windows\System32\"
        );
    }

    #[test]
    fn ensure_system_dirs_unknown_root_is_noop() {
        // SystemRoot 不可知(None / 空串)→ 原样放行,绝不编造路径。
        assert_eq!(
            ensure_system_dirs(r"C:\tools".to_string(), None),
            r"C:\tools"
        );
        assert_eq!(
            ensure_system_dirs(r"C:\tools".to_string(), Some("")),
            r"C:\tools"
        );
    }

    #[test]
    fn ensure_system_dirs_tolerates_trailing_backslash_root() {
        assert_eq!(
            ensure_system_dirs(r"C:\tools".to_string(), Some(r"C:\Windows\")),
            r"C:\tools;C:\Windows\System32"
        );
    }

    #[test]
    fn windows_child_path_with_appends_system32_backstop() {
        // 合成收尾保底:快照 + 注册表都不含 System32 时补上(2026-10-10,
        // curl.exe / where.exe 找不到 bug 的兜底)。
        let merged = windows_child_path_with(
            Some(r"C:\Users\a\.nvm\bin"),
            Some(r"C:\Program Files\nodejs"),
            None,
            Some(r"C:\Windows"),
        )
        .expect("registry present → Some");
        assert_eq!(
            merged,
            r"C:\Users\a\.nvm\bin;C:\Program Files\nodejs;C:\Windows\System32"
        );
    }

    #[test]
    fn windows_child_path_with_system32_already_present_not_duplicated() {
        let merged = windows_child_path_with(
            None,
            Some(r"c:\windows\system32;C:\tools"),
            None,
            Some(r"C:\Windows"),
        )
        .expect("registry present → Some");
        assert_eq!(merged, r"c:\windows\system32;C:\tools");
    }

    /// 接线 tripwire(同 augmented_path_includes_dynamic_npm_prefix 的
    /// 函数体限定模式):windows_child_path 的 cfg(windows) 包装必须把
    /// npm 动态 prefix 纳入合成 —— 否则「run_shell/PTY 找不到自定义
    /// prefix 下的 CLI」静默回归,而纯函数测试(手工注入 prefix)全绿。
    #[test]
    fn windows_child_path_wrapper_merges_npm_prefix() {
        let src = include_str!("detect.rs");
        let start = src
            .find("pub fn windows_child_path(snapshot_path: Option<&str>) -> Option<String> {")
            .expect("windows_child_path not found");
        let end = src[start..]
            .find("pub fn windows_child_path_with(")
            .map(|o| start + o)
            .expect("windows_child_path_with not found");
        let body = &src[start..end];
        assert!(
            body.contains("npm_global_prefix()"),
            "windows_child_path must merge npm_global_prefix() into the child PATH — \
             without it agents installed into a custom npm prefix stay invisible \
             to run_shell and new terminal tabs (the W3.4 regression returns)"
        );
        assert!(
            body.contains("windows_registry_path()"),
            "windows_child_path must live-read the registry PATH (W1.2 freshness) — \
             dropping it freezes PATH at the boot snapshot again"
        );
        assert!(
            body.contains("SystemRoot"),
            "windows_child_path must pass SystemRoot through to \
             windows_child_path_with (the System32 backstop, 2026-10-10) — \
             without it curl.exe / where.exe stay invisible when the registry \
             PATH expansion loses %SystemRoot%\\system32"
        );
    }
}
