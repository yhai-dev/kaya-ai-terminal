//! PTY environment helpers — pure (no Tauri) functions that
//! resolve the user's home, query environment identity, resolve
//! the LLM-facing locked-root cwd, and capture the user's full
//! env as a login shell would see it.
//!
//! All four are stateless and `pub(crate)` re-exported via
//! `crate::pty::env::*`. Originally lived in `src-tauri/src/pty.rs`
//! — moved here in Task 2 of the kaya-cli refactor so the
//! `kaya-core` crate can host the LLM `probe_env` tool (which
//! needs `probe_env` itself) without taking on the rest of the
//! PTY runtime (the runtime moves in Task 4).
//!
//! These functions are independent of `portable_pty` / `tokio`
//! — `probe_env` shells out to `<shell> -c`(POSIX 形态;Windows
//! PowerShell 形态为 `-NoProfile -Command`,Phase 1d)synchronously; the
//! path resolvers are pure; `capture_user_env` shells out to
//! `<shell> -l -c 'printenv -0'`(Windows 整体跳过,直接返回进程 env,
//! 见函数注释). They can be called from any
//! context, async or sync.

use std::collections::HashMap;
use std::process::Command;
use std::sync::{Arc, OnceLock};

/// 单点 home 解析:Unix 读 $HOME;Windows GUI 进程通常没有 HOME,
/// fallback %USERPROFILE%。全仓库所有 ~/.kaya 派生路径都从这里走,
/// 不再各自 env::var("HOME")(Windows 移植 Phase 1a, 2026-08-24)。
///
/// Mirrors the Tauri `get_home_dir` command the frontend calls, but
/// kept as a regular `pub fn` so non-Tauri callers (CLI, tests, the
/// `lib.rs::setup` shell) can use it directly. Returns `None` when
/// neither variable is set (or the set value is empty) — callers that
/// historically tolerated an unset HOME keep their old fallback (`.`
/// / empty path), callers that require a home turn `None` into an
/// explicit error.
pub fn get_home_dir() -> Option<std::path::PathBuf> {
    fn non_empty(key: &str) -> Option<std::path::PathBuf> {
        std::env::var_os(key)
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        non_empty("HOME").or_else(|| non_empty("USERPROFILE"))
    }
    #[cfg(windows)]
    {
        pick_home_windows(non_empty("HOME"), non_empty("USERPROFILE"))
    }
}

/// Windows 分支的 home 选择(纯函数,macOS host 可测 —— 与 policy.rs
/// 的 OsFlavor `_for(flavor)` 显式传参模式同思路;review 2026-08-24
/// Important-2)。**USERPROFILE 优先**(Windows GUI 进程的标准 home);
/// HOME 兜底,但仅接受 Win32 绝对路径 —— git-bash 里 HOME 是 MSYS
/// 形态(`/c/Users/<name>`),原样接受会 join 出 `C:\c\Users\<name>\.kaya`
/// 错目录,conversations/audit/history 全落错位置,且与 OSC 7 跟踪的
/// 真实 cwd 不一致。Unix 行为不变(HOME 优先)。
#[cfg(any(windows, test))]
fn pick_home_windows(
    home: Option<std::path::PathBuf>,
    userprofile: Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    userprofile.or_else(|| home.filter(|h| is_win32_absolute_path(&h.to_string_lossy())))
}

/// 「Win32 绝对路径」判定(纯函数;review 2026-08-24 Important-2/3
/// 共用):盘符绝对形态 `X:\...` / `X:/...`(盘符大小写不敏感)或
/// UNC `\\` 开头。MSYS/Cygwin 形态(`/c/Users/...`、`/usr/bin/...`)、
/// drive-relative(`C:foo`)、相对路径一律 false。
/// v2.3.3 起改 pub 且不再 cfg 门控:src-tauri 的 `validate_shell_path_inner`
/// (pty_tauri.rs)按显式 flavor 复用同一口径做「必须绝对路径」校验,
/// Windows 分支需在 macOS host 上可编译可测(与 `_for(flavor)` 惯例一致)。
pub fn is_win32_absolute_path(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() >= 2 && b[0] == b'\\' && b[1] == b'\\' {
        return true;
    }
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

/// Resolve the shell binary to use for short-lived subprocesses
/// like `probe_env`.
///
/// Order:
///   1. `$SHELL` env var (if set and non-empty — matches what the
///      user actually launched from, so the printed `Shell:` line
///      stays consistent with the `SHELL:` field the script reads)
///   2. `/bin/zsh` (matches the historical hardcode and what macOS
///      users expect — the desktop app's user PTY is `zsh -l`)
///   3. `/bin/bash` (POSIX fallback, always present on Linux/macOS
///      so a minimal Debian / Alpine container still works)
///
/// Kept here (not in `shell_resolver`) because it's only used by
/// `probe_env` for now; if the CLI starts shelling out too, lift it
/// to a dedicated module so both crates share one source of truth.
pub fn resolve_shell() -> String {
    // `$SHELL` 两平台都优先(Windows 移植 Phase 1d):git-bash 用户的
    // SHELL 指向 bash.exe,尊重用户实际启动环境,与 unix 语义一致。
    if let Ok(s) = std::env::var("SHELL") {
        if !s.is_empty() {
            #[cfg(not(windows))]
            {
                return s;
            }
            #[cfg(windows)]
            {
                // review 2026-08-24 Important-3:Windows 上 $SHELL 先做
                // 形态 + 存在性校验 —— git-bash 里 SHELL 是 MSYS 形态
                // (/usr/bin/bash),CreateProcess 无法解析,原样返回
                // 会让会话创建 / run_shell / probe_env 三入口 spawn
                // 全灭。拒收后落兜底链(pwsh.exe → powershell.exe)。
                if shell_env_acceptable_windows(&s, std::path::Path::new(&s).is_file()) {
                    return s;
                }
                // fall through 到兜底链
            }
        }
    }
    resolve_shell_fallback()
}

/// Windows 上 $SHELL 值的采用判定(纯函数;review 2026-08-24
/// Important-3):必须是 Win32 绝对路径 **且** 文件存在,二者缺一
/// 即落兜底链。文件存在性作参数注入(is_file 是 I/O),判定逻辑本身
/// 保持纯函数、macOS host 可测。
///
/// follow-up(首版不做):MSYS 形态翻译(`/usr/bin/bash` →
/// `Git\usr\bin\bash.exe`)—— 需要定位 Git 安装根,首版直接落
/// pwsh 兜底链,行为 fail-safe。
#[cfg(any(windows, test))]
fn shell_env_acceptable_windows(s: &str, path_exists: bool) -> bool {
    is_win32_absolute_path(s) && path_exists
}

/// `$SHELL` 缺省时的兜底链。Unix:`/bin/zsh` → `/bin/bash`(历史语义,
/// macOS 零回归)。
#[cfg(not(windows))]
fn resolve_shell_fallback() -> String {
    if std::path::Path::new("/bin/zsh").exists() {
        return "/bin/zsh".to_string();
    }
    "/bin/bash".to_string()
}

/// `$SHELL` 缺省时的兜底链(Windows 移植 Phase 1d, 2026-08-24):
/// `pwsh.exe`(PowerShell 7,查 PATH 存在性)→ `powershell.exe`
/// (Windows 自带,最终兜底 —— 即便 PATH 异常找不到也返回裸名,由
/// `Command::new` 走系统目录解析)。
#[cfg(windows)]
fn resolve_shell_fallback() -> String {
    let path_env = std::env::var("PATH").unwrap_or_default();
    for name in ["pwsh.exe", "powershell.exe"] {
        if let Some(found) = find_executable_on_path_in(name, &path_env) {
            return found;
        }
    }
    "powershell.exe".to_string()
}

/// 纯函数:在 `;` 分隔的 PATH 字符串里找可执行文件(Windows 形态)。
/// 只判 `is_file` —— Windows 没有 unix mode bits,`.exe` 存在即可执行。
/// 不引入 `which` crate 也不复用 `agents::detect::find_on_path_in`
/// (那个是 `:` 分隔 + unix 可执行位的 macOS 形态)。
/// `cfg(any(windows, test))`:Windows 生产路径 + macOS host 上的单测。
#[cfg(any(windows, test))]
fn find_executable_on_path_in(name: &str, path_env: &str) -> Option<String> {
    for dir in path_env.split(';') {
        // review 2026-08-24 Minor-3:Windows PATH 允许带引号的段
        // (`"C:\Program Files\PowerShell\7";...`,含空格路径的常见
        // 写法),不剥引号 join 出的候选路径永远 is_file=false。
        let dir = dir.trim_matches('"');
        if dir.is_empty() {
            continue;
        }
        let candidate = std::path::Path::new(dir).join(name);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

/// 用户 PTY 会话的 shell 裁决(Windows 移植 hotfix,2026-08-25):
/// `create_shell_session`(pty_tauri.rs)的唯一入口。`requested` 来自前端
/// persisted store(`shell.shell`,默认值是硬编码的 "/bin/zsh" —— macOS
/// 语义,Windows 上不存在该文件)。
///
/// - Unix:requested 必须通过 `unix_shell_path_usable`(绝对路径 + 是
///   文件 + 有可执行位)才采用,否则落 `resolve_shell()` 兜底链
///   (2026-10-04 review M6 —— 此前非空值原样透传,任何能写 persisted
///   store 的上下文(XSS / 旧版无校验配置)都能让 app 以用户权限
///   spawn 任意本地二进制;无效值此前是 spawn 必败、tab Disconnected,
///   落兜底链严格更好)。自定义 shell(fish / nix store 路径)满足
///   「存在 + 可执行」即放行,不做 shell 名白名单。
/// - Windows:requested 必须通过 `shell_env_acceptable_windows`(Win32
///   绝对路径 + 文件存在)才采用,否则落 `resolve_shell()` 兜底链
///   ($SHELL 校验 → pwsh.exe → powershell.exe)。不做这层校验时,前端
///   默认的 "/bin/zsh" 原样进 `CommandBuilder::new`,ConPTY spawn 直接
///   失败,表现为「shell 连不上、重连也不行」(重连走同一条 D1 路径,
///   拿同一个 persisted 值,失败确定性复现)。
pub fn resolve_session_shell(requested: Option<String>) -> String {
    // v2.3.3 review 批次2-1(2026-09-18):requested 为 None **或 trim 后
    // 为空**时一律走平台兜底链(unix 与 Windows 同口径)。此前 unix 分支的
    // `unwrap_or_else` 会把 Some("") 原样透传 —— 旧版 Settings 无校验时
    // 存入的空值永远无自愈,spawn 必败、tab Disconnected;Windows 分支的
    // `!s.is_empty()` 也挡不住纯空白串。
    let requested = requested.filter(|s| !s.trim().is_empty());
    #[cfg(not(windows))]
    {
        match requested {
            Some(s) if unix_shell_path_usable(&s) => s,
            _ => resolve_shell(),
        }
    }
    #[cfg(windows)]
    {
        resolve_session_shell_windows(
            requested.as_deref(),
            |s| std::path::Path::new(s).is_file(),
            resolve_shell,
        )
    }
}

/// 2026-10-04 review 修复(M6):Unix 侧 requested shell 的最小校验 ——
/// 绝对路径 + 是文件 + 有可执行位(任一不满足即落兜底链)。注意副作用:
/// v2.3.3 R2 的已知缝隙「`" /bin/zsh "`(首尾空白)永不自愈」随之闭合
/// —— 带空白的值不是合法路径,现在也落兜底链。
#[cfg(unix)]
fn unix_shell_path_usable(p: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let path = std::path::Path::new(p);
    if !path.is_absolute() {
        return false;
    }
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// Windows 分支的纯函数核心(与 `shell_env_acceptable_windows` 同模式:
/// 文件存在性 / fallback 以参数注入,判定逻辑保持纯函数、macOS host 可测)。
#[cfg(any(windows, test))]
fn resolve_session_shell_windows(
    requested: Option<&str>,
    path_exists: impl Fn(&str) -> bool,
    fallback: impl Fn() -> String,
) -> String {
    match requested {
        Some(s) if !s.is_empty() && shell_env_acceptable_windows(s, path_exists(s)) => {
            s.to_string()
        }
        _ => fallback(),
    }
}

/// 按文件名判定 shell 是否 PowerShell(pwsh / powershell,大小写不敏感,
/// 容忍路径前缀与 `.exe` 后缀)。纯函数 —— Windows 移植 Phase 1d。
/// git-bash 的 `bash.exe` / `sh.exe` 不在此列,走 unix 参数形态。
///
/// Phase 2(2026-08-24)改 pub:用户 PTY 的 `create_shell_session`
/// (pty_tauri.rs)也按它分派 spawn 形态(PowerShell → per-tab init.ps1
/// + `-NoExit -NoLogo -File`;其他 shell → 原 ZDOTDIR/zshrc 路径)。
pub fn is_powershell_name(shell: &str) -> bool {
    let base = shell.rsplit(['/', '\\']).next().unwrap_or(shell);
    let lower = base.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    matches!(stem, "pwsh" | "powershell")
}

/// 文件名判定 bash(容忍路径/大小写/`.exe`)。2026-09-11(M5):Windows
/// git-bash 的 `bash.exe` 与 unix 的 `/bin/bash` 都命中,spawn 时走
/// `--rcfile` 路径(bash 忽略 ZDOTDIR,旧实现让 git-bash 拿不到 per-tab
/// 历史 / OSC sentinel / OSC7)。
pub fn is_bash_name(shell: &str) -> bool {
    let base = shell.rsplit(['/', '\\']).next().unwrap_or(shell);
    let lower = base.to_ascii_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower) == "bash"
}

/// run_shell 子进程的执行参数形态,按 shell 类型分派(Windows 移植
/// Phase 1d, 2026-08-24)。调用方(run_shell 执行层)统一走这里,
/// 不再各自硬编码 `-f -c`。
///
/// - Unix shell:按 shell 名分派(zsh `-f` / bash `--norc` / 其余仅
///   `-c`)—— 不 source 用户 rc,防 alias 绕过 policy/safety gate。
///   注意 `-f` 只对 zsh 是 no-rc(bash 是 noglob,会破坏 glob),故不能
///   一刀切,详见下方实现注释与 [`shell_no_rc_flag`]。
/// - PowerShell(pwsh.exe / powershell.exe):`["-NoProfile", "-Command",
///   "<UTF-8 prelude>; <cmd>"]`(`-NoProfile` 不加载 `$PROFILE`,与 `zsh -f`
///   同设计意图:profile 里的 function / alias 不展开,policy 扫的字面
///   命令名即实际执行;W1.3 起 `-Command` 串前注入
///   `[Console]::OutputEncoding=UTF8` prelude,防中文 Windows GBK 乱码)
pub fn shell_exec_args(shell: &str, command: &str) -> Vec<String> {
    if is_powershell_name(shell) {
        vec![
            "-NoProfile".to_string(),
            "-Command".to_string(),
            // W1.3(2026-08-25):UTF-8 prelude —— Windows PowerShell 5.1
            // 重定向输出默认走系统 ANSI codepage(中文系统 GBK),下游
            // UTF-8 解码会乱码;对齐 probe_env 的 powershell_probe_script
            // 先例。prelude 在 policy/safety gate 之后注入(gate 查的是
            // LLM 原始命令,不经过本函数),分号不触发 safety 误拦。
            //
            // W1.4(2026-08-28)读侧补一行:PS 5.1 的 Get-Content /
            // Select-String / Import-Csv 等 -Encoding 默认值是 Default
            // (系统 ANSI codepage),读无 BOM 的 UTF-8 文件时在 .NET
            // 字符串层就已生成「鍏ㄥ灚」式乱码,之后按任何编码写出、
            // Rust 按任何编码解码都只是无损往返错字,只有读侧能修。
            // $PSDefaultParameterValues 只活在本次 -NoProfile -Command
            // 子进程里,零持久副作用;pwsh 7 默认已是 UTF-8,这行对它是
            // 无害 no-op。run_shell 按 policy 是只读工具,'*:Encoding'
            // 顺带改变 Out-File 写默认(5.1 下变 UTF-8 带 BOM)无实际
            // 影响面。
            format!("[Console]::OutputEncoding=[System.Text.Encoding]::UTF8; $PSDefaultParameterValues['*:Encoding']='utf8'; {command}"),
        ]
    } else {
        // 2026-09-11(H2 修复):`-f` 不是通用的「不加载 rc」旗标 —— 它是
        // zsh 的 NO_RCS,但在 bash/dash/sh 里是 **noglob**,会让命令里的
        // glob 静默不展开(实测 `bash -f -c 'echo /bin/zs*'` 输出字面量
        // `/bin/zs*`;去掉 `-f` 才展开)。影响 Linux、把 bash 当登录 shell
        // 的 macOS 用户、以及 Windows git-bash(`$SHELL=bash.exe` 走本分支)。
        // 按 shell 名分派:zsh → `-f`(保持原隔离语义);bash → `--norc`
        // (非交互 bash 本就不读 rc,`--norc` 明确禁 rc 且不影响 glob);
        // 其余(sh/dash/fish…)→ 仅 `-c`。
        match shell_no_rc_flag(shell) {
            Some(flag) => vec![flag.to_string(), "-c".to_string(), command.to_string()],
            None => vec!["-c".to_string(), command.to_string()],
        }
    }
}

/// shell 的「不加载用户 rc」参数(见 [`shell_exec_args`])。
/// 容忍路径前缀 / 大小写 / `.exe` 后缀(git-bash `bash.exe`)。None = 该
/// shell 无需此旗标(非交互调用本就不 source rc)。
fn shell_no_rc_flag(shell: &str) -> Option<&'static str> {
    let base = shell.rsplit(['/', '\\']).next().unwrap_or(shell);
    let lower = base.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    match stem {
        "zsh" => Some("-f"),
        "bash" => Some("--norc"),
        _ => None,
    }
}

/// Windows PATH 合成(纯函数核心,W1.2):Machine PATH 在前、User PATH
/// 在后(与 Windows 进程 env 合成规则一致),`;` 拆分、剥引号、跳过
/// 空段、按小写键保序去重(Windows 路径大小写不敏感)。
pub fn merge_windows_path(machine: Option<&str>, user: Option<&str>) -> String {
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for src in [machine, user].into_iter().flatten() {
        for seg in src.split(';') {
            let seg = seg.trim_matches('"').trim();
            if seg.is_empty() {
                continue;
            }
            if seen.insert(seg.to_ascii_lowercase()) {
                out.push(seg.to_string());
            }
        }
    }
    out.join(";")
}

/// 展开 REG_EXPAND_SZ 中的 `%VAR%`(纯函数,W1.2)。`lookup` 查不到的
/// 变量保留 `%NAME%` 原样(fail-safe:不丢段,由下游 is_file 判定)。
pub fn expand_windows_env_vars(value: &str, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) if end > 0 => {
                let name = &after[..end];
                match lookup(name) {
                    Some(v) => out.push_str(&v),
                    None => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[end + 1..];
            }
            // 落单 % / 空 %%:原样保留并继续。
            _ => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// 注册表 PATH 合并结果的出口判定(final review 修复波,2026-08-25):
/// 键存在但内容为空(或只含空段)时 merge 得空串 —— 空串不能当
/// `Some(PATH)` 交给调用方,否则 `cmd.env("PATH", "")` 会把子进程
/// PATH 清空(比回落 boot 快照更糟)。空串按「读不到」处理,返回
/// None,调用方走既有快照回落。提成纯函数:cfg(windows) 的注册表
/// 真读不可 host 测,空判定在这里测。
// 仅 cfg(windows) 的 windows_registry_path 与测试引用 —— 非
// Windows 非 test 构建下是 dead code,allow 掉(理由同上)。
#[cfg_attr(not(windows), allow(dead_code))]
fn non_empty_merged_path(merged: String) -> Option<String> {
    if merged.is_empty() {
        None
    } else {
        Some(merged)
    }
}

/// PATH 条目合并(review round-3,2026-08-26):primary 全量保留在前,
/// extra 中 primary 没有的条目按序追加。Windows PATH 大小写不敏感,
/// 去重按小写比较;空段丢弃;条目原样保留(不剥引号,避免改写
/// primary 的用户配置)。消费方:run_shell / 用户 PTY 经
/// `agents::detect::windows_child_path` 单点(2026-09-07)合流
/// 快照 PATH、注册表 extras 与 npm 动态 prefix —— 纯函数,macOS host
/// 可测。
// 仅 cfg(windows) 的 run_shell 接线路径与测试引用 —— 非 Windows 非
// test 构建下是 dead code,allow 掉(同 non_empty_merged_path)。
#[cfg_attr(not(windows), allow(dead_code))]
pub fn merge_windows_path_entries(primary: &str, extra: &str) -> String {
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<&str> = Vec::new();
    for seg in primary.split(';').chain(extra.split(';')) {
        if seg.is_empty() {
            continue;
        }
        if seen.insert(seg.to_ascii_lowercase()) {
            out.push(seg);
        }
    }
    out.join(";")
}

/// 快照 map 里 PATH 的大小写不敏感查找(2026-09-07 review D1):
/// Windows 进程环境块里该键约定为混合大小写 `Path`(`std::env::vars()`
/// 枚举时保留原始大小写),`HashMap::get("PATH")` 在真机 Windows 上
/// 静默 miss —— pty_tauri.rs 曾因此被「快照 primary」合成分支整体
/// 失效(D1),run_shell.rs 的 inline `eq_ignore_ascii_case` 才是对的。
/// 收敛为单点 helper,两个调用点共用。
///
/// 返回(原始键名, 值):回写子进程 env 时用原始键名覆盖 —— 与
/// `apply_inherited_env` / 快照注入 loop 写入的是同一个键,任何
/// env-block 序列化语义下都不会出现 `Path`/`PATH` 双键并存
/// (portable-pty 0.9.0 `EnvEntry::map_key` 在 Windows 下
/// `to_lowercase` 去重、std `Command` 的 `CommandEnv` 同样大小写
/// 归一,原键回写在两种语义下都安全)。
pub fn path_entry_case_insensitive(env: &HashMap<String, String>) -> Option<(&str, &str)> {
    env.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
        .map(|(k, v)| (k.as_str(), v.as_str()))
}

/// `%VAR%` 展开的三级查找链(2026-10-10,curl 找不到 bug 的洞 A
/// 修复):进程 env → HKLM Environment 全表 → HKCU Environment 全表,
/// 全程大小写不敏感(Windows 环境变量名语义)。旧实现只查进程 env:
/// 注册表 Machine PATH 是 REG_EXPAND_SZ、惯用 `%SystemRoot%\system32`,
/// 凡是不在 kaya 进程 env 里的变量(非 Explorer 启动、精简父进程、或
/// 只存在于注册表的 Machine 变量如 %JAVA_HOME%)都会留下字面 `%VAR%\…`
/// 死段 —— Windows PATH 搜索不展开环境变量,该段指向的目录对子进程
/// 永远不可见。
///
/// machine / user 两张表的键在构建时已转小写;进程 env map 条目量级
/// 小,直接 eq_ignore_ascii_case 线性扫(本查找只在注册表 PATH 合成
/// 时跑,不是热路径)。
///
/// 查找顺序是刻意的「进程 env → machine → user」(machine 先于 user):
/// 与 PATH 合成时 Machine 段在前、User 段在后的合并顺序一致。注意这与
/// Windows 对非 Path 变量的实际组合语义(user 覆盖 machine)相反 ——
/// 这里的用途是展开 PATH 里的 `%VAR%`,镜像 PATH 合并序更贴合。
pub fn registry_env_lookup(
    process: &HashMap<String, String>,
    machine: &HashMap<String, String>,
    user: &HashMap<String, String>,
    name: &str,
) -> Option<String> {
    process
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.clone())
        .or_else(|| machine.get(&name.to_ascii_lowercase()).cloned())
        .or_else(|| user.get(&name.to_ascii_lowercase()).cloned())
}

/// Windows:读一个 Environment hive(HKLM/HKCU),返回 (Path 值, 全表
/// 变量 map)。全表 map 供 `%VAR%` 展开的三级查找链使用(键统一转
/// 小写)。值按类型分流(2026-10-10 洞 B 修复):Path 被第三方工具写成
/// REG_MULTI_SZ 时 `get_value::<String>` 直接失败,旧实现把整个 hive
/// 静默丢掉(返回 None → 调用方回落 boot 快照冻结);现在 REG_SZ /
/// REG_EXPAND_SZ 按字符串读、REG_MULTI_SZ 用 `;` join,其余不可字符串
/// 化的类型只跳过该值,不再拖累整表。
#[cfg(windows)]
fn read_environment_hive(
    root: winreg::HKEY,
    subkey: &str,
) -> Option<(Option<String>, HashMap<String, String>)> {
    use winreg::enums::RegType;
    use winreg::RegKey;
    let key = RegKey::predef(root).open_subkey(subkey).ok()?;
    let mut path = None;
    let mut vars = HashMap::new();
    for (name, value) in key.enum_values().filter_map(|r| r.ok()) {
        let text: Option<String> = match value.vtype {
            RegType::REG_SZ | RegType::REG_EXPAND_SZ => key.get_value::<String, _>(&name).ok(),
            RegType::REG_MULTI_SZ => key
                .get_value::<Vec<String>, _>(&name)
                .ok()
                .map(|parts| parts.join(";")),
            _ => None,
        };
        let Some(text) = text else { continue };
        if name.eq_ignore_ascii_case("Path") {
            path = Some(text.clone());
        }
        vars.insert(name.to_ascii_lowercase(), text);
    }
    Some((path, vars))
}

/// Windows:从注册表**现读** Machine + User PATH 合并结果(W1.2)。
/// 现读不缓存 —— 两次注册表查询是微秒级;无状态 = kaya 长驻期间装的
/// Node/npm(安装器写注册表 + 广播 WM_SETTINGCHANGE,长驻进程收不到)
/// 在下一次 run_shell / detect / install 立即可见,无需重启 app。
/// 两个键都读不到返回 None(调用方回落 boot 快照,行为与首版一致,
/// 2026-10-10 起调用点会落一条 warn 级 app_log)。
///
/// `%VAR%` 展开走三级查找链(2026-10-10,`registry_env_lookup`):
/// 进程 env → HKLM Environment 全表 → HKCU Environment 全表。只在
/// 注册表里定义的变量(%JAVA_HOME% 等)也能展开;三级都查不到才
/// 保留 `%NAME%` 原样(fail-safe,见 expand_windows_env_vars 注释)。
#[cfg(windows)]
pub fn windows_registry_path() -> Option<String> {
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    let (machine_path, machine_vars) = read_environment_hive(
        HKEY_LOCAL_MACHINE,
        r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
    )
    .unwrap_or_default();
    let (user_path, user_vars) =
        read_environment_hive(HKEY_CURRENT_USER, "Environment").unwrap_or_default();
    if machine_path.is_none() && user_path.is_none() {
        return None;
    }
    let process: HashMap<String, String> = std::env::vars().collect();
    let lookup = |name: &str| registry_env_lookup(&process, &machine_vars, &user_vars, name);
    let machine = machine_path.map(|v| expand_windows_env_vars(&v, &lookup));
    let user = user_path.map(|v| expand_windows_env_vars(&v, &lookup));
    non_empty_merged_path(merge_windows_path(machine.as_deref(), user.as_deref()))
}

/// 非 Windows 平台无注册表概念:恒 None,调用方走既有快照路径。
#[cfg(not(windows))]
pub fn windows_registry_path() -> Option<String> {
    None
}

/// Query the environment's core identity (OS, hostname, user,
/// home, shell, locked-root cwd, date, kaya version).
///
/// Spawns a one-shot `<shell> -c <script>` subprocess (shell chosen
/// by `resolve_shell()` — `$SHELL` > `/bin/zsh` > `/bin/bash`) — does
/// NOT go through any PTY session, does NOT cache. The LLM
/// `probe_env` tool adds a 60s in-memory cache on top of this; the
/// Tauri command (`pub fn probe_env` in `src-tauri/src/pty.rs`)
/// calls this directly without any caching.
///
/// Failure modes:
///   - shell spawn failure → `Err("probe_env: failed to spawn shell: …")`
///   - shell non-zero exit → `Err("probe_env: shell exited with status …: stderr=…")`
///
/// Missing individual fields (e.g. `sw_vers` not on PATH, hostname
/// not available) are rendered as `<unknown>` rather than failing
/// — the LLM still gets useful partial info on minimal Linux
/// containers.
pub fn probe_env() -> Result<String, String> {
    // OS detection runs in the shell itself (no `std::env::consts::OS`
    // branching on the Rust side) so the same compiled binary gives the
    // right `OS:` line on both macOS (`sw_vers -productVersion`) and
    // Linux (pretty name from `/etc/os-release`, with `lsb_release -ds`
    // and a `uname -sr` final fallback for minimal containers).
    //
    // Each branch is guarded so a missing binary degrades to
    // `<unknown>` rather than failing the whole probe — the LLM still
    // gets useful partial info on minimal Linux containers (matching
    // the historical "missing field renders as <unknown>" contract
    // documented at the top of this module).
    const POSIX_SCRIPT: &str = r#"
        printf '# Environment\n'
        os_version=
        if [ "$(uname -s 2>/dev/null)" = "Darwin" ]; then
            os_version="$(sw_vers -productVersion 2>/dev/null)"
        elif [ -r /etc/os-release ]; then
            os_version="$(. /etc/os-release && echo "$PRETTY_NAME" 2>/dev/null)"
        fi
        if [ -z "$os_version" ] && command -v lsb_release >/dev/null 2>&1; then
            os_version="$(lsb_release -ds 2>/dev/null)"
        fi
        printf -- '- OS: %s (%s)\n' \
            "${os_version:-<unknown>}" \
            "$(uname -sr 2>/dev/null || echo '<unknown>')"
        printf -- '- Hostname: %s\n' "$(hostname -s 2>/dev/null || echo '<unknown>')"
        printf -- '- User: %s\n' "$(whoami 2>/dev/null || echo '<unknown>')"
        printf -- '- Home: %s\n' "${HOME:-<unknown>}"
        printf -- '- Shell: %s' "${SHELL:-<unknown>}"
        zsh_version=$(zsh --version 2>/dev/null | awk '{print $2}')
        if [ -n "$zsh_version" ]; then
            printf ' (zsh %s)\n' "$zsh_version"
        else
            printf ' (<unknown>)\n'
        fi
        printf -- '- CWD (locked root): %s\n' "${YH_CWD:-~/.kaya}"
        printf -- '- Date: %s\n' "$(date '+%Y-%m-%d %H:%M:%S %Z' 2>/dev/null || echo '<unknown>')"
        printf -- '- kaya: %s\n' "${YH_VERSION:-dev}"
    "#;
    // 用 resolve_shell() 而不是硬编码 /bin/zsh:在 Debian/Ubuntu (/usr/bin/zsh)、
    // Alpine、minimal container 上 zsh 不一定在 /bin/zsh,而 `RunShellTool` 已经
    // 用 `self.shell` 走相同模式。`Command::new` 仍然吃绝对路径,所以即便 PATH
    // 为空(测试里会临时 set_var("PATH", "") 或 daemon 启动场景)也找得到 shell。
    //
    // Windows 移植 Phase 1d:脚本与参数形态按 resolved shell 的文件名分派
    // (is_powershell_name),不按 cfg —— git-bash 用户的 $SHELL 指向 bash.exe
    // 时仍跑 POSIX 脚本,PowerShell 时跑 PowerShell 脚本。两形态输出契约
    // 完全一致(`# Environment` 头 + 8 行 `- Key: value`,缺字段 <unknown>)。
    let shell = resolve_shell();
    let mut cmd = Command::new(&shell);
    if is_powershell_name(&shell) {
        cmd.args(["-NoProfile", "-Command"])
            .arg(powershell_probe_script(&shell));
    } else {
        cmd.arg("-c").arg(POSIX_SCRIPT);
    }
    // W1.1(2026-08-25):probe 也是裸 spawn 控制台 exe,抑制弹窗。
    crate::process::no_window(&mut cmd);
    let output = cmd
        .output()
        .map_err(|e| format!("probe_env: failed to spawn shell: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "probe_env: shell exited with status {}: stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// probe_env 的 PowerShell 脚本(Windows 移植 Phase 1d, 2026-08-24)。
/// 输出契约与 POSIX 脚本逐行一致:`# Environment` 头 + 8 行
/// `- Key: value`,缺字段渲染 `<unknown>` —— 前端 / 测试 / system
/// prompt 消费的 schema 两平台无漂移。
///
/// 选型说明:与 POSIX 路径同构(一次性子进程跑脚本),不走 Rust 侧
/// `std::env::vars()` 直取 —— 保持 `probe_env()` 的「单口子进程 +
/// 脚本降级」结构不变,改动面最小。
///
/// `shell` 拼进 `- Shell:` 行(对应 POSIX 脚本的 `${SHELL}`);单引号
/// 按 PowerShell 规则转义(`'` → `''`)。
/// 首行强制 `[Console]::OutputEncoding` 为 UTF-8:Windows PowerShell
/// 5.1 重定向 stdout 默认走系统 ANSI codepage,中文 Windows 上会产出
/// 非 UTF-8 字节(下游 `from_utf8_lossy` 会损失字符)。
fn powershell_probe_script(shell: &str) -> String {
    let shell_escaped = shell.replace('\'', "''");
    format!(
        r#"[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$ErrorActionPreference = 'SilentlyContinue'
Write-Output '# Environment'
$osVersion = [System.Environment]::OSVersion.VersionString
if ([string]::IsNullOrEmpty($osVersion)) {{ $osVersion = '<unknown>' }}
Write-Output "- OS: $osVersion (Windows)"
$hn = $env:COMPUTERNAME
if ([string]::IsNullOrEmpty($hn)) {{ $hn = '<unknown>' }}
Write-Output "- Hostname: $hn"
$u = [Environment]::UserName
if ([string]::IsNullOrEmpty($u)) {{ $u = '<unknown>' }}
Write-Output "- User: $u"
$h = $env:USERPROFILE
if ([string]::IsNullOrEmpty($h)) {{ $h = '<unknown>' }}
Write-Output "- Home: $h"
$psv = $PSVersionTable.PSVersion.ToString()
Write-Output "- Shell: '{shell_escaped}' (PowerShell $psv)"
$c = $env:YH_CWD
if ([string]::IsNullOrEmpty($c)) {{ $c = '~/.kaya' }}
Write-Output "- CWD (locked root): $c"
Write-Output "- Date: $(Get-Date -Format 'yyyy-MM-dd HH:mm:ss zzz')"
$v = $env:YH_VERSION
if ([string]::IsNullOrEmpty($v)) {{ $v = 'dev' }}
Write-Output "- kaya: $v"
"#
    )
}

/// Capture the user's full env as seen by `zsh -l` (the shell the
/// user PTY uses — see `src-tauri/src/pty_tauri.rs::create_shell_session`
/// line 107: `cmd.arg("-l")`). Returns null-separated `KEY=VALUE`
/// pairs parsed into a `HashMap<String, String>`. Values preserve
/// newlines verbatim.
///
/// The capture uses `printenv -0` (NUL-separated output, BSD/GNU
/// portable — present on macOS and every Linux distro) so values
/// containing `=` or newlines survive parsing intact. Runs as a
/// one-shot subprocess at app boot — NOT a long-lived probe.
///
/// Aliases are NOT captured: the `-c` body doesn't execute anything
/// that aliases could resolve; only env VAR=VALUE pairs. This is the
/// same property the LLM `run_shell` tool relies on when it spawns
/// `zsh -f -c <cmd>` (anti-alias-by-rc — see `tools/run_shell.rs`
/// doc-comment around line 348). Here we use `-l` deliberately
/// because we WANT rc files to run (so nvm/brew setup their PATH
/// before `printenv` runs).
///
/// **The caller is responsible for scrubbing each value** via
/// `crate::llm::scrub::scrub_text(…, Strict)` before storing in
/// `LLMState::env_snapshot` — see `src-tauri/src/lib.rs::setup`
/// for the wiring. We deliberately don't scrub here so this
/// function stays a thin I/O wrapper with no LLM-policy dependency
/// (the `pty::env` module is foundational; `llm::scrub` lives
/// one layer up).
///
/// Failure modes:
///   - shell spawn failure → `Err("capture_user_env: failed to spawn shell: …")`
///   - shell non-zero exit → `Err("capture_user_env: shell exited with status …: stderr=…")`
///   - shell hang (rc file blocks) → after `CAPTURE_USER_ENV_TIMEOUT`
///     the child is killed and `Err("capture_user_env: shell timed out …")`
///     returned — callers fall back to the same empty-env path as any
///     other failure, so a hung rc can no longer wedge app boot forever
///   - non-UTF8 env chunk → `Err("capture_user_env: non-UTF8 env chunk: …")`
///
/// Windows(Phase 1d):以上全部不适用 —— 函数直接返回进程 env,
/// 不 spawn 任何子进程,永不 Err(见函数体 cfg 分支注释)。
pub fn capture_user_env() -> Result<HashMap<String, String>, String> {
    // Windows 移植 Phase 1d(2026-08-24):整体跳过 login-shell 捕获。理由:
    // (1) Windows GUI app 从 Explorer / 开始菜单启动时已继承完整用户
    //     环境 —— macOS launchd 最小 env(round-70/127 要解决的病根)
    //     在 Windows 不存在;
    // (2) Windows 没有 login shell 概念:PowerShell `$PROFILE` 是脚本
    //     不是 env 来源,`powershell -Command` 抓到的 env 与进程 env
    //     一致,跑了也是空转(还白付一次 ~百毫秒进程启动)。
    // 直接返回当前进程 env 作为「用户 env」快照:调用方契约不变
    // (lib.rs::setup 逐值 Strict scrub → env_snapshot;set_inherited_env
    // → PTY 注入),run_shell 子进程拿到的 env 与用户终端一致。
    #[cfg(windows)]
    {
        return Ok(std::env::vars().collect());
    }
    #[cfg(not(windows))]
    {
        let bytes = capture_user_env_bytes(&resolve_shell())?;
        parse_env_bytes(&bytes)
    }
}

/// Round-127 (2026-07-18, user-reported): tmux scroll doesn't work
/// because the user-facing PTY inherits launchd's minimal env
/// (PATH=/usr/bin:/bin:/usr/sbin:/sbin, no TERM, no LANG, no
/// brew/nvm). Round-70 (2026-07-06) already captures the user's
/// full env at boot for the LLM's `run_shell` subprocess, but the
/// env was kept private to `LLMState::env_snapshot` and never
/// shared with the user-facing PTY spawn path.
///
/// The fix: stash the boot-time env snapshot in a process-global
/// `OnceLock<Arc<HashMap>>` so both consumers (LLM run_shell +
/// user-facing PTY) can read it. `set_inherited_env` is called
/// once at app boot from `lib.rs::setup`; `inherited_env` is
/// read by `create_shell_session` to inject each (k, v) into
/// the PTY's `CommandBuilder::env()` chain.
///
/// The PTY is the user's own terminal — they already have access
/// to their full env (they can type `env` and see it). Injecting
/// the snapshot doesn't broaden kaya's attack surface. The
/// existing round-70 `LLMState::env_snapshot` separately scrubs
/// each VALUE before storage; for the user-facing PTY we skip
/// scrubbing because the user is the consumer — they see whatever
/// they had.
///
/// `OnceLock::get()` returns `None` if `set_inherited_env` was
/// never called (test env, CLI without boot, or graceful
/// degradation when `capture_user_env` failed at boot). The
/// create_shell_session path falls through to launchd-only env
/// in that case (pre-round-127 behavior) — not a panic.
static INHERITED_ENV: OnceLock<Arc<HashMap<String, String>>> = OnceLock::new();

/// Populate the process-wide inherited-env cache. Idempotent
/// after the first successful set (subsequent calls are silently
/// dropped — OnceLock only takes the first value). Call from
/// `lib.rs::setup` after `capture_user_env` resolves.
pub fn set_inherited_env(env: Arc<HashMap<String, String>>) {
    let _ = INHERITED_ENV.set(env);
}

/// Read the inherited env. Returns `None` if `set_inherited_env`
/// has not been called yet. Cheap clone of the `Arc` — call as
/// often as needed (per-PTY-spawn is fine).
pub fn inherited_env() -> Option<Arc<HashMap<String, String>>> {
    INHERITED_ENV.get().cloned()
}

/// review 修复(robustness):`zsh -l -c 'printenv -0'` 原来用
/// `Command::output()` 无超时 —— rc 文件挂起(网络盘上的 .zshrc、
/// rc 里的交互式 read 等)会让 `lib.rs::setup` 的 block_on 永久卡住,
/// app 启动挂死。R3 修复(L8):5s 对慢 rc(nvm/conda/大型 oh-my-zsh)
/// 过紧,真机会退化到空 env(PATH 丢失);放宽到 15s —— boot 一次性
/// 成本,超时仍 kill 子进程并 Err,调用方走既有的失败 fallback(空 env,
/// 见 lib.rs / kaya-cli llm_setup.rs 的 `unwrap_or_default()`)。
const CAPTURE_USER_ENV_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Shell-spawning helper for `capture_user_env`. Public so tests
/// can override the shell binary (the live call site uses
/// `resolve_shell()` which respects `$SHELL`).
pub fn capture_user_env_bytes(shell: &str) -> Result<Vec<u8>, String> {
    capture_user_env_bytes_with_timeout(shell, CAPTURE_USER_ENV_TIMEOUT)
}

/// 带超时参数的版本 —— 超时路径测试用短 timeout + 慢命令模拟挂起的
/// rc,测试本身保持毫秒级。
///
/// 实现:spawn + 轮询 `try_wait` + deadline。不依赖 tokio —— 本函数
/// 在 `lib.rs::setup` 的 `tauri::async_runtime::block_on` 内以同步
/// 方式被调用,纯 std 在任何上下文都能跑。
///
/// 已知取舍:stdout/stderr 在子进程退出后才一次性 drain。printenv
/// 输出典型只有几 KB,远小于 64KB 管道缓冲,正常路径不会在 write
/// 上阻塞;病态超大 env 把管道写满时子进程退不出 → 按超时 kill 处
/// 理,与挂起同一 fallback,不会死锁。
pub fn capture_user_env_bytes_with_timeout(
    shell: &str,
    timeout: std::time::Duration,
) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut child = Command::new(shell)
        .arg("-l")
        .arg("-c")
        .arg("printenv -0")
        // review round-2 修复(Important):stdin 必须显式置 null,对齐
        // 旧 `Command::output()` 的文档行为(stdin 关闭)。`spawn()` 默认
        // 继承父进程 stdin —— rc 里若有交互式 `read`,旧行为是立即读到
        // EOF、capture 正常完成;继承 stdin 时(kaya-cli 从终端运行)会
        // 阻塞满超时再被 kill,退化为空 env fallback,还可能吞掉用户的
        // 一行终端输入。
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("capture_user_env: failed to spawn shell: {e}"))?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // 子进程已退出(try_wait 已 reap):管道里残留的数据
                // 在 write 端关闭后仍可读,read_to_end 拿到全部输出。
                let mut stdout = Vec::new();
                if let Some(mut out) = child.stdout.take() {
                    out.read_to_end(&mut stdout).map_err(|e| {
                        format!("capture_user_env: failed to read shell stdout: {e}")
                    })?;
                }
                let mut stderr = Vec::new();
                if let Some(mut err) = child.stderr.take() {
                    err.read_to_end(&mut stderr).map_err(|e| {
                        format!("capture_user_env: failed to read shell stderr: {e}")
                    })?;
                }
                if !status.success() {
                    return Err(format!(
                        "capture_user_env: shell exited with status {}: stderr={}",
                        status,
                        String::from_utf8_lossy(&stderr)
                    ));
                }
                return Ok(stdout);
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    // 超时:kill + wait(reap),不留 zombie。调用方
                    // 对 Err 走空 env fallback,启动不再永久挂起。
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "capture_user_env: shell timed out after {timeout:?}; killed"
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("capture_user_env: failed to wait on shell: {e}"));
            }
        }
    }
}

/// Parse NUL-separated `KEY=VALUE` bytes into a HashMap. Public
/// so tests can exercise the parser with crafted inputs without
/// spawning a shell.
///
/// Rules:
///   - Empty chunks (leading / trailing / consecutive NULs) are
///     silently skipped. Some shells print a trailing NUL after the
///     last entry; the split-off empty trailing chunk must not
///     become an entry.
///   - Chunks without `=` are silently dropped (defensive against
///     `set -a`-style weirdness or stray rc output).
///   - Chunks with multiple `=` keep everything after the FIRST
///     `=` as the value (so `KEY=a=b=c` parses to value `a=b=c`).
///   - Non-UTF8 chunks return Err — env values should always be
///     valid UTF-8 on macOS / Linux; if a future port to Windows
///     (or a corrupted rc file) breaks this assumption, fail
///     loudly at capture time rather than passing lossy data
///     downstream.
pub fn parse_env_bytes(bytes: &[u8]) -> Result<HashMap<String, String>, String> {
    let mut map = HashMap::new();
    for chunk in bytes.split(|b| *b == 0) {
        if chunk.is_empty() {
            continue;
        }
        let s = std::str::from_utf8(chunk)
            .map_err(|e| format!("capture_user_env: non-UTF8 env chunk: {e}"))?;
        if let Some((k, v)) = s.split_once('=') {
            map.insert(k.to_string(), v.to_string());
        }
        // Lines without '=' silently dropped.
    }
    Ok(map)
}

/// Resolve the YH_CWD value to inject into the PTY shell environment.
///
/// `cwd` comes from the frontend (store.shell.cwd). The path may be:
///   - None / empty / whitespace-only → fall back to `~/.kaya`
///     (the historical probe_env default — keeps the LLM-facing
///     "locked root" hint populated even for callers that don't pass
///     a cwd yet)
///   - `~` → expand to $HOME
///   - `~/foo` → expand to $HOME/foo
///   - Anything else → use verbatim (assumed absolute)
///   - Note: we intentionally do NOT `canonicalize` the path; the cwd
///     the LLM sees in probe_env should match the path the user typed
///     (round-91: CwdBar UI removed, but the contract is the same —
///     user-typed path preserved verbatim before the PTY's post-create
///     `cd`).
///
/// **All four cases expand `~` to $HOME** (2026-06-23). The None branch
/// previously returned the literal string `~/.kaya` which
/// `std::process::Command::current_dir` cannot consume — kaya-cli's
/// run_shell subprocess would fail to chdir on every turn when
/// `run_shell.cwd` was unconfigured. The policy gate's
/// `is_path_in_trusted_root` handles `~` via `expand_tilde` so the
/// previous literal-`~` form worked for path checks; the chdir path
/// is the one that broke.
///
/// Mirrors `src-tauri/src/pty.rs::resolve_yh_cwd` (which itself is
/// pub(crate) — the rest of `pty.rs` is the Tauri-flavored runtime
/// and moves in Task 4).
pub fn resolve_yh_cwd(cwd: Option<&str>) -> String {
    let s = cwd.map(str::trim).filter(|s| !s.is_empty());
    let expand = |s: &str| -> String {
        // home 走单点 get_home_dir(Windows 移植 Phase 1a):Windows 下
        // `~` 展开同样解析到 home($HOME → %USERPROFILE%)。拼接仍用
        // `/` 分隔符 —— Windows 路径分隔符归一化属 Phase 2 范围。
        let home = || {
            get_home_dir()
                .map(|h| h.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        if s == "~" {
            let h = home();
            if h.is_empty() {
                "~".to_string()
            } else {
                h
            }
        } else if let Some(rest) = s.strip_prefix("~/") {
            format!("{}/{}", home().trim_end_matches('/'), rest)
        } else {
            s.to_string()
        }
    };
    match s {
        None => expand("~/.kaya"),
        Some(s) => expand(s),
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────
//
// Mirrors the `resolve_yh_cwd` / `probe_env` tests from
// `src-tauri/src/pty.rs::tests`. They were originally colocated
// with the rest of pty.rs's tests; the move puts them with the
// functions they cover. The PTY-side tests will continue to call
// these helpers via `kaya_core::pty::env::*` after the Task 4
// move — the cargo test output then reports them once (Rust
// deduplicates by binary), not twice.

/// 测试进程环境修改共用同一把锁。保留 ENV_LOCK 名字兼容 SHELL / PATH
/// 用例，但它与 HOME_ENV_LOCK 是同一静态锁，避免临时 unset HOME
/// 打断其它测试的日志分区、history 或配置目录作用域。
#[cfg(test)]
pub(crate) use crate::history::io::HOME_ENV_LOCK as ENV_LOCK;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn environment_mutations_wait_for_home_log_scope() {
        let _home_scope = crate::history::io::HOME_ENV_LOCK.lock();
        assert!(
            ENV_LOCK.try_lock().is_none(),
            "HOME 日志作用域内不能通过另一把环境锁修改 HOME"
        );
    }

    /// RAII guard that restores a list of env vars on drop — mirrors
    /// `pty::configure::tests::EnvGuard`. Guarantees restoration even
    /// if the test panics mid-flight, so a parallel test reading
    /// `$SHELL` / `$PATH` / etc. mid-race can't see a stale value.
    /// The earlier manual `match saved { ... }` pattern in this
    /// module skipped restoration on panic — a real race that
    /// leaked `SHELL` to `probe_env`'s tests during pre-push
    /// verification (round-70 followup).
    struct EnvGuard {
        _saved: Vec<(&'static str, Option<String>)>,
    }
    impl EnvGuard {
        fn set(overrides: &[(&'static str, Option<&str>)]) -> Self {
            let saved: Vec<_> = overrides
                .iter()
                .map(|(name, _)| (*name, std::env::var(name).ok()))
                .collect();
            for (name, val) in overrides {
                match val {
                    Some(v) => std::env::set_var(name, v),
                    None => std::env::remove_var(name),
                }
            }
            Self { _saved: saved }
        }
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (name, saved) in &self._saved {
                match saved.as_deref() {
                    Some(v) => std::env::set_var(name, v),
                    None => std::env::remove_var(name),
                }
            }
        }
    }

    // Cargo runs tests in parallel by default; std::env::set_var /
    // remove_var are documented as not safe to call concurrently with
    // each other or with reads. The probe_env "missing sw_vers" test
    // sets PATH="" which would race against any other test that
    // reads PATH. Serialize env mutations through this mutex so the
    // "set PATH empty" path can't overlap with a "read PATH" path.
    //
    // Round-70 (2026-07-06): the lock was hoisted to module scope
    // (see the `ENV_LOCK` re-export above the `tests` mod
    // declaration) so sibling test modules that mutate SHELL
    // (notably `tools::probe_env::tests`) can share it. The
    // per-module duplicate that used to live here didn't
    // coordinate with those other modules — a real race we hit
    // during pre-push verification.

    // —— resolve_yh_cwd ——
    //
    // None / empty / whitespace tests pin the EXPANDED form
    // (`$HOME/.kaya`, not the literal `~/.kaya`)
    // because the function now expands `~` in all branches. Previously
    // the None branch returned the literal tilde-prefixed string which
    // `Command::current_dir` cannot consume — see the doc-comment on
    // `resolve_yh_cwd` for the full rationale.
    //
    // 这些测试读 HOME 作为期望值,必须持 ENV_LOCK:同模块的
    // get_home_dir_* 测试会临时 unset HOME(Windows 移植 Phase 1a
    // 新增),不加锁会在并行跑时读到被清空的 HOME 而 panic。

    /// 平台自适应的 fake home(Windows CI 修复,2026-08-25):Unix 的
    /// get_home_dir 取 HOME,Windows 取 USERPROFILE(优先)—— 两个变量
    /// 设成同一个值,断言期望值与平台无关。此前测试直接
    /// `std::env::var("HOME").unwrap()`,Windows runner 上 HOME 未设
    /// 直接 panic。
    fn fake_home_guard(tag: &str) -> (EnvGuard, String) {
        let home = format!("/tmp/kaya-env-test-{tag}");
        let guard = EnvGuard::set(&[
            ("HOME", Some(home.as_str())),
            ("USERPROFILE", Some(home.as_str())),
        ]);
        (guard, home)
    }

    #[test]
    fn resolve_yh_cwd_none_falls_back_to_default() {
        let _guard = ENV_LOCK.lock();
        let (_env, home) = fake_home_guard("cwd-none");
        let v = resolve_yh_cwd(None);
        assert_eq!(v, format!("{home}/.kaya"));
    }

    #[test]
    fn resolve_yh_cwd_empty_string_falls_back_to_default() {
        let _guard = ENV_LOCK.lock();
        let (_env, home) = fake_home_guard("cwd-empty");
        let v = resolve_yh_cwd(Some(""));
        assert_eq!(v, format!("{home}/.kaya"));
    }

    #[test]
    fn resolve_yh_cwd_whitespace_only_falls_back_to_default() {
        let _guard = ENV_LOCK.lock();
        let (_env, home) = fake_home_guard("cwd-ws");
        let v = resolve_yh_cwd(Some("   "));
        assert_eq!(v, format!("{home}/.kaya"));
    }

    #[test]
    fn resolve_yh_cwd_is_chdir_usable() {
        // Regression: the previous literal `~/.kaya` default
        // passed `Command::current_dir` a string that wasn't a valid
        // path on any platform. kaya-cli's run_shell subprocess
        // failed to chdir on every turn when `run_shell.cwd` was
        // unconfigured. The expanded form must be an absolute path
        // that `std::path::Path::is_absolute()` accepts.
        let _guard = ENV_LOCK.lock();
        let v = resolve_yh_cwd(None);
        let p = std::path::Path::new(&v);
        assert!(
            p.is_absolute(),
            "resolve_yh_cwd(None) must yield an absolute path; got: {v:?}"
        );
    }

    #[test]
    fn resolve_yh_cwd_absolute_passes_through() {
        let v = resolve_yh_cwd(Some("/Users/example/Projects"));
        assert_eq!(v, "/Users/example/Projects");
    }

    #[test]
    fn resolve_yh_cwd_tilde_expands_to_home() {
        let _guard = ENV_LOCK.lock();
        let (_env, home) = fake_home_guard("cwd-tilde");
        let v = resolve_yh_cwd(Some("~"));
        assert_eq!(v, home);
    }

    #[test]
    fn resolve_yh_cwd_tilde_slash_expands_to_home_subpath() {
        let _guard = ENV_LOCK.lock();
        let (_env, home) = fake_home_guard("cwd-tilde-slash");
        let v = resolve_yh_cwd(Some("~/Developer"));
        assert_eq!(v, format!("{home}/Developer"));
    }

    // —— probe_env ——

    /// Windows CI 修复(2026-08-25):把 SHELL 钉到系统自带的 Windows
    /// PowerShell 全路径。此前 probe_env 走 resolve_shell 的实时解析,
    /// 在 Windows runner 上依赖 PATH 里能搜到 pwsh/powershell(搜不到
    /// 就 spawn 失败 "program not found");钉全路径后确定性成立,且
    /// 顺带真测了 PowerShell probe 脚本路径(is_powershell_name 分派)。
    #[cfg(windows)]
    fn pin_shell_to_windows_powershell() -> EnvGuard {
        EnvGuard::set(&[(
            "SHELL",
            Some(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"),
        )])
    }

    /// PowerShell 的 Write-Output 走 CRLF,POSIX 脚本是 LF;断言行内容
    /// 前统一归一成 LF,两平台同一套断言。
    #[cfg(windows)]
    fn normalize_crlf(s: String) -> String {
        s.replace("\r\n", "\n")
    }

    #[cfg(not(windows))]
    fn normalize_crlf(s: String) -> String {
        s
    }

    #[test]
    fn probe_env_returns_core_identity() {
        // 调 probe_env 返 Markdown 文本,断言 7 个关键行都在
        //
        // Take `ENV_LOCK` so a parallel `probe_env_handles_missing_sw_vers`
        // can't clear `PATH` mid-run and make `probe_env` exit non-zero
        // (it depends on `uname` / `whoami` / `date` being on PATH).
        // Without the lock, this test raced against the missing-sw_vers
        // test and intermittently failed with `exit status: 42`
        // (pre-push run 2026-07-07). Round-132 scope: `SHELL_SPAWN_LOCK`
        // only guards the spawn itself; the rest of the test body runs
        // lock-free so parallel tests don't serialize on a global
        // mutex that's held for the duration of string matching.
        let _guard = ENV_LOCK.lock();
        #[cfg(windows)]
        let _shell = pin_shell_to_windows_powershell();
        let out = {
            let _spawn_guard = crate::pty::SHELL_SPAWN_LOCK.lock();
            probe_env().expect("probe_env should succeed in test env")
        };
        let out = normalize_crlf(out);
        assert!(out.contains("- OS:"), "missing OS line: {out}");
        assert!(out.contains("- Hostname:"), "missing Hostname line: {out}");
        assert!(out.contains("- User:"), "missing User line: {out}");
        assert!(out.contains("- Home:"), "missing Home line: {out}");
        assert!(out.contains("- Shell:"), "missing Shell line: {out}");
        assert!(
            out.contains("- CWD (locked root):"),
            "missing CWD line: {out}"
        );
        assert!(out.contains("- Date:"), "missing Date line: {out}");
        assert!(out.contains("- kaya:"), "missing version line: {out}");
        // 文件头
        assert!(
            out.starts_with("# Environment\n"),
            "should start with # Environment header"
        );
    }

    #[test]
    fn probe_env_handles_missing_sw_vers() {
        // Round-132 SHELL_SPAWN_LOCK (scope guard): see
        // probe_env_returns_core_identity. The spawn-only scope is
        // necessary so a flaky `probe_env` body can't pin the lock
        // while another test waits.
        let _guard = ENV_LOCK.lock();
        #[cfg(windows)]
        let _shell = pin_shell_to_windows_powershell();
        // 把 PATH 临时改空,模拟 sw_vers 找不到;断言 OS 行还有内容(可能含 <unknown>)不崩
        // (Windows 分支:SHELL 已钉全路径,PATH 清空不影响 spawn;
        // PowerShell probe 脚本全程 cmdlet/.NET,不依赖 PATH,语义等价)
        let saved = std::env::var("PATH").unwrap_or_default();
        std::env::set_var("PATH", "");
        let out = {
            let _spawn_guard = crate::pty::SHELL_SPAWN_LOCK.lock();
            probe_env().expect("probe_env should not crash on missing sw_vers")
        };
        std::env::set_var("PATH", saved);
        let out = normalize_crlf(out);
        // OS 行必须存在,内容可以含 <unknown> 但不能空
        let os_line = out
            .lines()
            .find(|l| l.starts_with("- OS:"))
            .expect("OS line must exist even when sw_vers missing");
        assert!(
            os_line.len() > "- OS:".len(),
            "OS line should have some content"
        );
    }

    #[test]
    fn probe_env_os_line_populated_with_real_value() {
        // Regression for the 2026-06-22 cross-platform probe_env
        // refactor: the OS line must contain SOMETHING that isn't
        // `<unknown>` on a normal dev machine. Previously the OS line
        // was hardcoded to `sw_vers -productVersion || <unknown>`, so
        // on Linux (where `sw_vers` doesn't exist) it would always
        // render `<unknown>` even though `/etc/os-release` is right
        // there. After the fix, the shell script falls back to
        // `/etc/os-release` → `lsb_release -ds` → `uname -sr` and at
        // least one of them resolves on a normal dev machine.
        //
        // Take `ENV_LOCK` so a parallel `probe_env_handles_missing_sw_vers`
        // can't clear `PATH` mid-run and make every `sw_vers` /
        // `lsb_release` / `uname` lookup fail at once — without the
        // lock, the OS line collapses to `<unknown> (<unknown>)` and
        // the test flakes. Round-132 spawn-only scope so parallel
        // tests don't serialize on the global spawn mutex.
        let _guard = ENV_LOCK.lock();
        #[cfg(windows)]
        let _shell = pin_shell_to_windows_powershell();
        let out = {
            let _spawn_guard = crate::pty::SHELL_SPAWN_LOCK.lock();
            probe_env().expect("probe_env should succeed in test env")
        };
        let out = normalize_crlf(out);
        let os_line = out
            .lines()
            .find(|l| l.starts_with("- OS:"))
            .expect("OS line must exist");
        // On macOS the value is e.g. "14.5 (Darwin 23.6.0)" — must
        // contain a real number + uname kernel. On Linux it's
        // something like "Ubuntu 22.04 LTS (Linux 6.5.0-xx)" — same
        // shape. We assert the line is non-trivial and the `<unknown>`
        // count doesn't saturate the value.
        assert!(os_line.len() > 15, "OS line looks empty: {os_line:?}");
        // Belt-and-suspenders: at least one of the three OS-probing
        // methods must have succeeded, leaving a digit somewhere in
        // the line (version number). This locks the "no more
        // all-`<unknown>`" invariant the user reported.
        let has_digit = os_line.chars().any(|c| c.is_ascii_digit());
        assert!(
            has_digit,
            "OS line should contain a version digit (real value, not all-<unknown>): {os_line:?}"
        );
    }

    // —— capture_user_env / parse_env_bytes —— (round-70, 2026-07-06)
    //
    // Regression tests for the LLM run_shell env capture path. The
    // boot-time capture spawns `<shell> -l -c 'printenv -0'` to get
    // the user's full env (nvm-sourced PATH, brew shellenv, JAVA_HOME,
    // etc.) and parses the NUL-separated output into a HashMap. The
    // boot code then scrubs each value at `ScrubLevel::Strict` before
    // storing it on `LLMState::env_snapshot`; `RunShellTool` injects
    // the snapshot into its subprocess.
    //
    // We split the function into `capture_user_env_bytes` (I/O) +
    // `parse_env_bytes` (pure) so the parser tests don't need to
    // spawn a shell at all — they exercise edge cases like embedded
    // newlines, multiple `=` signs, stray chunks, and non-UTF8 bytes
    // with deterministic fixtures. `capture_user_env` (the public
    // live path) is exercised separately with a `$SHELL` override
    // pointing at a tiny test script.

    // Round-127 (2026-07-18, user-reported tmux scroll regression):
    // the OnceLock is the contract between `lib.rs::setup` (writer,
    // once at boot) and `create_shell_session` (reader, per PTY
    // spawn). Review F-2 (2026-07-20) rewrote this test — the
    // original claimed to be `#[ignore]`d (it wasn't), accepted
    // EITHER branch of a dual-outcome assertion as valid (vacuous),
    // and referenced a `read_returns_what_writer_set` test that
    // never existed. The observable contracts are: (a) set is
    // idempotent and never panics (boot is single-shot — OnceLock
    // keeps the FIRST value, which is the production semantic), and
    // (b) after a set, `inherited_env()` is Some. Which Arc wins is
    // inherently unassertable here (process-global state, undefined
    // test ordering — a hard limitation of OnceLock testability);
    // the boot wiring itself ("lib.rs::setup actually calls
    // set_inherited_env") is locked by the source tripwire
    // `boot_path_calls_set_inherited_env` in src-tauri's
    // pty_tauri round_127_tests.
    #[test]
    fn inherited_env_round_trip() {
        // PRECONDITION (review round-2 F-4): this test is the ONLY
        // `set_inherited_env` caller in this test binary (production's
        // `lib.rs::setup` is not linked into kaya-core tests), so this
        // set WINS the OnceLock and the strong value-equality
        // assertion below is valid. If a future test adds another
        // setter, ordering becomes undefined and the assertion must
        // be downgraded — this comment is the guardrail.
        let env = Arc::new(
            std::iter::once(("PATH".to_string(), "/round-127/test".to_string()))
                .collect::<HashMap<_, _>>(),
        );
        set_inherited_env(Arc::clone(&env));
        // Idempotent: a second set is a silent no-op, never a panic,
        // and must NOT replace the first value (boot is single-shot).
        set_inherited_env(Arc::new(HashMap::new()));
        assert_eq!(
            inherited_env(),
            Some(env),
            "inherited_env must return the FIRST-set Arc (OnceLock semantics); \
             a wrong/empty value here would silently break the user-PTY env"
        );
    }

    #[test]
    fn parse_env_bytes_returns_expected_keys() {
        let input = b"FOO=bar\0BAZ=qux\0";
        let map = parse_env_bytes(input).expect("parse should succeed");
        assert_eq!(map.get("FOO"), Some(&"bar".to_string()));
        assert_eq!(map.get("BAZ"), Some(&"qux".to_string()));
        assert_eq!(map.len(), 2);
    }

    #[test]
    fn parse_env_bytes_preserves_embedded_newlines() {
        // Env values can contain newlines (multiline exports). The
        // NUL-separated `printenv -0` format is the only way to
        // round-trip these intact; the split-on-NUL parser must
        // keep the entire multi-line value as one entry.
        let input = b"MULTI=line1\nline2\nline3\0";
        let map = parse_env_bytes(input).expect("parse should succeed");
        assert_eq!(map.get("MULTI"), Some(&"line1\nline2\nline3".to_string()));
    }

    #[test]
    fn parse_env_bytes_preserves_equals_sign_in_values() {
        // split_once('=') splits on the FIRST '=' only, so values
        // containing additional '=' signs survive intact. This
        // matters for env vars like PATH that contain ':'-separated
        // paths and for hypothetical weird values like 'a=b=c'.
        let input = b"WEIRD=key=value=with=equals\0";
        let map = parse_env_bytes(input).expect("parse should succeed");
        assert_eq!(map.get("WEIRD"), Some(&"key=value=with=equals".to_string()));
    }

    #[test]
    fn parse_env_bytes_drops_lines_without_equals() {
        // Defensive: stray output (rc noise, `set -a` artifacts) that
        // doesn't have a `=` separator is silently dropped rather
        // than panicking or becoming a malformed entry.
        let input = b"FOO=bar\0stray_no_equals\0BAZ=qux\0";
        let map = parse_env_bytes(input).expect("parse should succeed");
        assert_eq!(map.len(), 2);
        assert_eq!(map.get("FOO"), Some(&"bar".to_string()));
        assert_eq!(map.get("BAZ"), Some(&"qux".to_string()));
    }

    #[test]
    fn parse_env_bytes_handles_empty_input() {
        let map = parse_env_bytes(b"").expect("parse should succeed");
        assert!(map.is_empty());
    }

    #[test]
    fn parse_env_bytes_handles_consecutive_nulls() {
        // Some shells (notably bash on certain distros) emit a
        // trailing NUL after the last entry; the split-off empty
        // chunk must be skipped without becoming an entry.
        let input = b"FOO=bar\0\0\0";
        let map = parse_env_bytes(input).expect("parse should succeed");
        assert_eq!(map.len(), 1);
        assert_eq!(map.get("FOO"), Some(&"bar".to_string()));
    }

    #[test]
    fn parse_env_bytes_handles_empty_value() {
        // `FOO=` (empty value, key with no = right side) must
        // become an entry with an empty value, not be dropped.
        // Empty values are valid env state.
        let input = b"FOO=\0BAR=nonempty\0";
        let map = parse_env_bytes(input).expect("parse should succeed");
        assert_eq!(map.get("FOO"), Some(&"".to_string()));
        assert_eq!(map.get("BAR"), Some(&"nonempty".to_string()));
        assert_eq!(map.len(), 2);
    }

    #[test]
    fn parse_env_bytes_rejects_non_utf8() {
        // Env values should always be valid UTF-8 on macOS / Linux.
        // If a future port to Windows or a corrupted rc file breaks
        // that assumption, fail loudly at capture time rather than
        // passing lossy data downstream (which would silently lose
        // env vars and confuse the LLM).
        // 0xFF 0xFE is not valid UTF-8 start byte.
        let input: &[u8] = &[b'F', b'O', b'O', b'=', 0xFF, 0xFE, 0];
        let r = parse_env_bytes(input);
        assert!(
            r.is_err(),
            "non-UTF8 env chunk should error, not silently drop or pass lossy"
        );
        assert!(
            r.unwrap_err().contains("non-UTF8"),
            "error should mention non-UTF8 so the failure is debuggable"
        );
    }

    #[test]
    fn capture_user_env_uses_shell_env() {
        // Round-132 SHELL_SPAWN_LOCK (spawn-only scope): see
        // probe_env_returns_core_identity for why we drop the spawn
        // guard before assertions.
        let _guard = ENV_LOCK.lock();
        // Round-trip the full capture path: spawn a fake $SHELL that
        // prints a known fixture, verify `capture_user_env` parses it
        // back. The fake shell doesn't need to source rc — we only
        // test the I/O + parse wiring here, not what `zsh -l` actually
        // does (that's a manual integration test, see the spec's
        // Verification §1).
        //
        // Use an RAII `EnvGuard` to restore SHELL on Drop (including
        // panic unwinds). The earlier manual `match saved { ... }`
        // pattern skipped restoration if the test panicked mid-body —
        // a real race we hit during pre-push verification
        // (`probe_env` saw the fake SHELL set by this test and
        // printed its output as if it were probe_env's stdout).
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let shell_path = dir.path().join("fake_shell.sh");
            std::fs::write(
                &shell_path,
                "#!/bin/sh\nprintf 'FAKE_VAR=fake_value\\0ANOTHER=test\\0'\n",
            )
            .expect("write fake shell");
            std::fs::set_permissions(
                &shell_path,
                std::os::unix::fs::PermissionsExt::from_mode(0o755),
            )
            .expect("chmod");

            let _shell_guard =
                EnvGuard::set(&[("SHELL", Some(shell_path.to_str().expect("utf8 path")))]);

            let map = {
                let _spawn_guard = crate::pty::SHELL_SPAWN_LOCK.lock();
                capture_user_env().expect("capture_user_env should succeed")
            };
            assert_eq!(
                map.get("FAKE_VAR"),
                Some(&"fake_value".to_string()),
                "captured env should contain FAKE_VAR from the fake shell's printenv -0 output"
            );
            assert_eq!(
                map.get("ANOTHER"),
                Some(&"test".to_string()),
                "captured env should contain ANOTHER"
            );
        }
    }

    #[test]
    fn capture_user_env_returns_empty_on_shell_failure() {
        // Round-132 SHELL_SPAWN_LOCK (spawn-only scope): see
        // probe_env_returns_core_identity.
        let _guard = ENV_LOCK.lock();
        // If the shell exits non-zero (e.g. rc file syntax error,
        // PATH-empty exec failure on a weird env), the capture
        // should error rather than return a partial / empty map
        // silently — the boot wiring in `lib.rs::setup` falls back
        // to an empty HashMap, but a non-zero shell exit must be
        // distinguishable from "the shell ran fine and printed
        // nothing".
        //
        // RAII EnvGuard (same reason as the test above).
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let shell_path = dir.path().join("failing_shell.sh");
            std::fs::write(&shell_path, "#!/bin/sh\nexit 42\n").expect("write");
            std::fs::set_permissions(
                &shell_path,
                std::os::unix::fs::PermissionsExt::from_mode(0o755),
            )
            .expect("chmod");

            let _shell_guard =
                EnvGuard::set(&[("SHELL", Some(shell_path.to_str().expect("utf8 path")))]);

            let err = {
                let _spawn_guard = crate::pty::SHELL_SPAWN_LOCK.lock();
                capture_user_env().expect_err("non-zero shell exit should error")
            };
            assert!(
                err.contains("shell exited with status"),
                "error should mention exit status; got: {err}"
            );
        }
    }

    #[test]
    fn capture_user_env_times_out_on_hung_shell() {
        // review 修复(robustness)回归锁:rc 挂起时 capture 必须在
        // timeout 后 kill 子进程并 Err(调用方 fallback 空 env),
        // 不能让 setup 的 block_on 永久卡住。用 `exec sleep 60` 的
        // 假 shell 模拟挂起的 rc(exec 让 sleep 替换 sh 进程,kill
        // 直接命中 sleep,不留孤儿);timeout 参数化为 100ms,测试
        // 本身应在毫秒级完成。
        let _guard = ENV_LOCK.lock();
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let shell_path = dir.path().join("hung_shell.sh");
            std::fs::write(&shell_path, "#!/bin/sh\nexec sleep 60\n").expect("write");
            std::fs::set_permissions(
                &shell_path,
                std::os::unix::fs::PermissionsExt::from_mode(0o755),
            )
            .expect("chmod");

            let started = std::time::Instant::now();
            let err = {
                let _spawn_guard = crate::pty::SHELL_SPAWN_LOCK.lock();
                capture_user_env_bytes_with_timeout(
                    shell_path.to_str().expect("utf8 path"),
                    std::time::Duration::from_millis(100),
                )
                .expect_err("hung shell must time out, not block forever")
            };
            let elapsed = started.elapsed();
            assert!(
                err.contains("timed out"),
                "error should mention timeout; got: {err}"
            );
            assert!(
                elapsed < std::time::Duration::from_secs(5),
                "timeout path itself must be fast; took {elapsed:?}"
            );
        }
    }

    #[test]
    fn capture_user_env_with_timeout_succeeds_on_fast_shell() {
        // 参数化 timeout 不破坏正常路径:快 shell 在 deadline 内退出,
        // stdout 字节完整返回(走通 spawn → try_wait → drain pipes)。
        let _guard = ENV_LOCK.lock();
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let shell_path = dir.path().join("fast_shell.sh");
            std::fs::write(&shell_path, "#!/bin/sh\nprintf 'A=1\\0B=2\\0'\n").expect("write");
            std::fs::set_permissions(
                &shell_path,
                std::os::unix::fs::PermissionsExt::from_mode(0o755),
            )
            .expect("chmod");

            let bytes = {
                let _spawn_guard = crate::pty::SHELL_SPAWN_LOCK.lock();
                capture_user_env_bytes_with_timeout(
                    shell_path.to_str().expect("utf8 path"),
                    std::time::Duration::from_secs(5),
                )
                .expect("fast shell should succeed within timeout")
            };
            let map = parse_env_bytes(&bytes).expect("parse");
            assert_eq!(map.get("A"), Some(&"1".to_string()));
            assert_eq!(map.get("B"), Some(&"2".to_string()));
        }
    }

    #[test]
    fn capture_user_env_null_stdin_lets_rc_read_hit_eof() {
        // review round-2 修复(Important)回归锁:Command 链上的
        // `.stdin(Stdio::null())` 必须与旧 `Command::output()` 行为对齐。
        // 假 shell 模拟「rc 里含交互式 `read` 的用户」:stdin 为 null 时
        // `read` 立即读到 EOF,脚本继续走完,capture 在短超时内正常完成;
        // 若 stdin 被继承(修复前),从交互式终端跑本测试时 `read` 会阻塞
        // 满 timeout 被 kill(并吞掉一行终端输入),本测试以 timeout Err
        // 失败 —— 正是 review 指出的退化场景。
        //
        // 注意:headless CI 里测试进程的 stdin 本身可能已是 /dev/null,
        // 修复前也可能通过(vacuous);本测试在交互式终端环境下是确定性
        // 回归锁,在 CI 里则固定 happy-path 行为。
        let _guard = ENV_LOCK.lock();
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let shell_path = dir.path().join("rc_read_shell.sh");
            std::fs::write(
                &shell_path,
                "#!/bin/sh\nread rc_answer\nprintf 'RC_READ=survived\\0'\n",
            )
            .expect("write");
            std::fs::set_permissions(
                &shell_path,
                std::os::unix::fs::PermissionsExt::from_mode(0o755),
            )
            .expect("chmod");

            let bytes = {
                let _spawn_guard = crate::pty::SHELL_SPAWN_LOCK.lock();
                capture_user_env_bytes_with_timeout(
                    shell_path.to_str().expect("utf8 path"),
                    std::time::Duration::from_secs(5),
                )
                .expect("rc with `read` must complete via stdin EOF, not time out")
            };
            let map = parse_env_bytes(&bytes).expect("parse");
            assert_eq!(map.get("RC_READ"), Some(&"survived".to_string()));
        }
    }

    // —— get_home_dir ——

    #[test]
    fn get_home_dir_returns_home_env_var() {
        // Windows CI 修复(2026-08-25):Unix 语义是「HOME 优先」;Windows
        // 分支 USERPROFILE 优先(pick_home_windows),两个语义相反,按平台
        // 分支断言。ENV_LOCK:与 get_home_dir_* 其它用例的 HOME/USERPROFILE
        // 交换互斥。
        let _guard = ENV_LOCK.lock();
        #[cfg(not(windows))]
        {
            // In the test runner HOME is set to the user running the tests
            // (cargo doesn't sanitize it). Compare to std::env directly.
            let v = get_home_dir();
            assert_eq!(v, std::env::var_os("HOME").map(std::path::PathBuf::from));
        }
        #[cfg(windows)]
        {
            let _env = EnvGuard::set(&[
                ("HOME", None),
                ("USERPROFILE", Some("C:\\Users\\kaya-test")),
            ]);
            assert_eq!(
                get_home_dir(),
                Some(std::path::PathBuf::from("C:\\Users\\kaya-test"))
            );
        }
    }

    #[test]
    fn get_home_dir_falls_back_to_userprofile() {
        // Windows 移植 Phase 1a:Windows GUI 进程通常没有 HOME 只有
        // %USERPROFILE% —— HOME 缺失(或为空)时必须 fallback 到
        // USERPROFILE。
        let _guard = ENV_LOCK.lock();
        let _env = EnvGuard::set(&[("HOME", None), ("USERPROFILE", Some("C:\\Users\\test"))]);
        assert_eq!(
            get_home_dir(),
            Some(std::path::PathBuf::from("C:\\Users\\test"))
        );
    }

    /// Unix 语义零回归:HOME 存在时永远优先,USERPROFILE 只是 fallback。
    /// Windows CI 修复(2026-08-25):`#[cfg(unix)]` 门控 —— Windows 分支
    /// 是相反的语义(USERPROFILE 优先,HOME 仅 Win32 绝对形态时兜底),
    /// 由 pick_home_windows_* 纯函数测试在 macOS host 上覆盖。
    #[cfg(unix)]
    #[test]
    fn get_home_dir_prefers_home_over_userprofile() {
        let _guard = ENV_LOCK.lock();
        let _env = EnvGuard::set(&[
            ("HOME", Some("/tmp/phase1a-home")),
            ("USERPROFILE", Some("C:\\Users\\test")),
        ]);
        assert_eq!(
            get_home_dir(),
            Some(std::path::PathBuf::from("/tmp/phase1a-home"))
        );
    }

    #[test]
    fn get_home_dir_none_when_both_unset() {
        // 「无 home 可用」只在两个变量都未设时成立 —— 需要显式报错的
        // 调用方(kaya-cli config / llm_setup / repl)靠这个 None 分支
        // fail loudly。
        let _guard = ENV_LOCK.lock();
        let _env = EnvGuard::set(&[("HOME", None), ("USERPROFILE", None)]);
        assert_eq!(get_home_dir(), None);
    }

    // —— Windows 分支的 home / $SHELL 判定(review 2026-08-24 ——
    //    Important-2/3,纯函数,macOS host 覆盖)——

    #[test]
    fn is_win32_absolute_path_accepts_drive_and_unc() {
        // 盘符绝对形态(两种分隔符、大小写不敏感)+ UNC。
        for s in [
            "C:\\Users\\example",
            "C:/Users/example",
            "c:\\users\\example",
            "D:\\",
            "\\\\server\\share",
        ] {
            assert!(is_win32_absolute_path(s), "{s:?} must be Win32 absolute");
        }
    }

    #[test]
    fn is_win32_absolute_path_rejects_msys_and_relative() {
        // MSYS/Cygwin 形态(git-bash 的 HOME / SHELL)、drive-relative、
        // 相对路径、空串一律拒。
        for s in [
            "/c/Users/example",
            "/usr/bin/bash",
            "C:foo",
            "C:",
            "foo\\bar",
            "",
            // UNC 必须是反斜杠 —— `//` 是 MSYS 形态,不接受。
            "//server/share",
        ] {
            assert!(
                !is_win32_absolute_path(s),
                "{s:?} must NOT be Win32 absolute"
            );
        }
    }

    #[test]
    fn pick_home_windows_prefers_userprofile_over_home() {
        // Important-2:Windows 上 USERPROFILE 是标准 home(GUI 进程),
        // 即使 HOME 存在且形态合法也排后。
        let home = Some(std::path::PathBuf::from("C:\\Users\\from-home"));
        let userprofile = Some(std::path::PathBuf::from("C:\\Users\\real"));
        assert_eq!(
            pick_home_windows(home, userprofile),
            Some(std::path::PathBuf::from("C:\\Users\\real"))
        );
    }

    #[test]
    fn pick_home_windows_accepts_win32_home_as_fallback() {
        // USERPROFILE 缺失时,Win32 绝对形态的 HOME 可作兜底。
        let home = Some(std::path::PathBuf::from("C:\\Users\\from-home"));
        assert_eq!(
            pick_home_windows(home, None),
            Some(std::path::PathBuf::from("C:\\Users\\from-home"))
        );
    }

    #[test]
    fn pick_home_windows_rejects_msys_home() {
        // 核心回归锁:git-bash 的 HOME=/c/Users/<name> 必须拒收 ——
        // 原样接受会 join 出 C:\c\Users\<name>\.kaya 错目录。USERPROFILE
        // 也缺失时返回 None(调用方走既有的「无 home」显式报错路径),
        // 绝不返回 MSYS 形态。
        let home = Some(std::path::PathBuf::from("/c/Users/example"));
        assert_eq!(
            pick_home_windows(
                home.clone(),
                Some(std::path::PathBuf::from("C:\\Users\\real"))
            ),
            Some(std::path::PathBuf::from("C:\\Users\\real"))
        );
        assert_eq!(pick_home_windows(home, None), None);
    }

    #[test]
    fn shell_env_acceptable_windows_requires_win32_absolute_and_existing() {
        // Important-3:Win32 绝对路径 + 文件存在,二者缺一即落兜底链。
        assert!(shell_env_acceptable_windows(
            "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe",
            true
        ));
        // 形态合法但文件不存在(拼错 / 已卸载)→ 拒。
        assert!(!shell_env_acceptable_windows(
            "C:\\missing\\pwsh.exe",
            false
        ));
        // MSYS 形态(/usr/bin/bash)→ 拒,即便存在性检查为真
        // (CreateProcess 解析不了 POSIX 形态,存在性无意义)。
        assert!(!shell_env_acceptable_windows("/usr/bin/bash", true));
        assert!(!shell_env_acceptable_windows("/usr/bin/bash", false));
        // 相对路径 → 拒。
        assert!(!shell_env_acceptable_windows("pwsh.exe", true));
    }

    // —— resolve_session_shell(2026-08-25 hotfix,Windows 安装版
    //    「shell 连不上,重连也不行」)——

    #[test]
    fn resolve_session_shell_windows_rejects_frontend_posix_default() {
        // 核心回归锁:前端 store 默认 shell 是硬编码 "/bin/zsh"
        // (src/lib/store.ts defaultShell),Windows fresh install 上该文件
        // 不存在,原样进 spawn 必败(ConPTY CreateProcess 解析不了 POSIX
        // 形态)。即便存在性检查为真(macOS host 上 /bin/zsh 确实存在),
        // POSIX 形态也必须拒。
        let got = resolve_session_shell_windows(Some("/bin/zsh"), |_| true, || "FALLBACK".into());
        assert_eq!(got, "FALLBACK");
    }

    #[test]
    fn resolve_session_shell_windows_fallback_cases() {
        // None / 空串 / MSYS 形态 / 形态合法但文件不存在 → 一律 fallback
        // (resolve_shell 兜底链:$SHELL 校验 → pwsh → powershell)。
        for (requested, exists) in [
            (None, false),
            (Some(""), false),
            (Some("/usr/bin/bash"), true),
            (Some("C:\\missing\\pwsh.exe"), false),
        ] {
            let got = resolve_session_shell_windows(requested, |_| exists, || "FALLBACK".into());
            assert_eq!(got, "FALLBACK", "{requested:?} must fall back");
        }
    }

    #[test]
    fn resolve_session_shell_windows_accepts_win32_absolute_existing() {
        // Win32 绝对路径 + 文件存在 → 采用(用户在 Settings 里配的
        // git-bash 全路径 / pwsh 全路径走这条)。
        let got = resolve_session_shell_windows(
            Some("C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe"),
            |_| true,
            || "FALLBACK".into(),
        );
        assert_eq!(
            got,
            "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_session_shell_unix_validation() {
        // 2026-10-04 review M6:Unix 分支从「非空原样透传」改为「绝对路径
        // + 是文件 + 有可执行位」最小校验,不通过落 resolve_shell 兜底链。
        let _guard = ENV_LOCK.lock();
        let _env = EnvGuard::set(&[("SHELL", None)]);
        // 不存在的路径 / 相对路径 / 目录 / 无可执行位 → 兜底
        let dir = tempfile::tempdir().unwrap();
        let not_exec = dir.path().join("not-a-shell");
        std::fs::write(&not_exec, "x").unwrap(); // 默认 0o644,无可执行位
        for requested in [
            "/nonexistent/fish".to_string(),
            "fish".to_string(),
            "/tmp".to_string(), // 目录不是文件
            not_exec.to_string_lossy().into_owned(),
        ] {
            let v = resolve_session_shell(Some(requested.clone()));
            assert!(
                v == "/bin/zsh" || v == "/bin/bash",
                "resolve_session_shell(Some({requested:?})) must fall back, got {v}"
            );
        }
        // 真实存在的 shell → 采用(自定义 shell 通道保留)
        let real = if std::path::Path::new("/bin/zsh").is_file() {
            "/bin/zsh"
        } else {
            "/bin/bash"
        };
        assert_eq!(resolve_session_shell(Some(real.to_string())), real);
        // None 走 resolve_shell 兜底链
        let v = resolve_session_shell(None);
        assert!(
            v == "/bin/zsh" || v == "/bin/bash",
            "resolve_session_shell(None) should pick /bin/zsh or /bin/bash, got {v}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_session_shell_unix_empty_or_blank_falls_back() {
        // v2.3.3 review 批次2-1(2026-09-18)回归锁:persisted store 里的
        // 空串 / 纯空白串(旧版 Settings 无校验存入)必须落兜底链自愈,
        // 不得原样透传给 spawn(必败、tab Disconnected)。
        let _guard = ENV_LOCK.lock();
        let _env = EnvGuard::set(&[("SHELL", None)]);
        for requested in ["", "   ", "\t"] {
            let v = resolve_session_shell(Some(requested.to_string()));
            assert!(
                v == "/bin/zsh" || v == "/bin/bash",
                "resolve_session_shell(Some({requested:?})) must fall back, got {v}"
            );
        }
        // 2026-10-04 review M6:v2.3.3 R2 的已知缝隙闭合 —— " /bin/zsh "
        // (trim 后非空、首尾带空白)不是合法路径,现在也落兜底链自愈
        // (此前原样透传,spawn 必败)。
        let v = resolve_session_shell(Some(" /bin/zsh ".to_string()));
        assert!(
            v == "/bin/zsh" || v == "/bin/bash",
            "resolve_session_shell(Some(\" /bin/zsh \")) must fall back, got {v}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn resolve_session_shell_windows_wiring_falls_back_for_posix_default() {
        // 生产接线冒烟(review 2026-08-25 Minor-3;仅 Windows CI 跑):
        // cfg(windows) 生产块(真实 is_file + 真实 resolve_shell 兜底链)
        // 对 persisted 的 "/bin/zsh" 必须落 pwsh/powershell。纯函数核心
        // 已由上面参数注入的测试在 macOS host 覆盖,本测试锁 wiring 本体。
        // "/bin/zsh" 不是 Win32 绝对形态,无论文件是否存在都必拒,确定性。
        let _guard = ENV_LOCK.lock();
        let _env = EnvGuard::set(&[("SHELL", None)]);
        let v = resolve_session_shell(Some("/bin/zsh".to_string()));
        assert!(
            is_powershell_name(&v),
            "persisted /bin/zsh on Windows must fall back to pwsh/powershell, got {v}"
        );
    }

    // —— resolve_shell ——

    #[test]
    fn resolve_shell_uses_shell_env_when_set() {
        // When $SHELL is set and non-empty, resolve_shell must honor it
        // before checking the filesystem — mirrors what the user actually
        // launched from, so the printed `Shell:` line stays consistent
        // with the script's own read of $SHELL.
        let _guard = ENV_LOCK.lock();
        #[cfg(not(windows))]
        {
            let _env = EnvGuard::set(&[("SHELL", Some("/usr/local/bin/fish"))]);
            assert_eq!(resolve_shell(), "/usr/local/bin/fish");
        }
        #[cfg(windows)]
        {
            // Windows CI 修复(2026-08-25):Windows 上 $SHELL 必须是 Win32
            // 绝对路径且文件存在才被采用(shell_env_acceptable_windows;
            // MSYS 形态如 /usr/local/bin/fish 会被拒收落兜底链)。造一个
            // 真实存在的假 shell 文件走「采用」分支。
            let dir = tempfile::tempdir().unwrap();
            let fake = dir.path().join("fake-shell.exe");
            std::fs::write(&fake, b"").unwrap();
            let fake_s = fake.to_string_lossy().into_owned();
            let _env = EnvGuard::set(&[("SHELL", Some(fake_s.as_str()))]);
            assert_eq!(resolve_shell(), fake_s);
        }
    }

    #[test]
    fn resolve_shell_falls_back_through_chain() {
        // With $SHELL unset and /bin/zsh present (the cargo test runner
        // on macOS dev machines), resolve_shell should pick /bin/zsh.
        // We can't easily fake "/bin/zsh missing" portably (it IS
        // present on macOS, and on Linux CI it's at /usr/bin/zsh
        // anyway), so we exercise the happy path here and the
        // /bin/bash fallback by clearing $SHELL and inspecting what
        // we actually get back — the test asserts one of the two
        // documented chain members, which is the only behavior the
        // contract promises.
        let _guard = ENV_LOCK.lock();
        let _env = EnvGuard::set(&[("SHELL", None)]);
        let v = resolve_shell();
        #[cfg(not(windows))]
        assert!(
            v == "/bin/zsh" || v == "/bin/bash",
            "resolve_shell should pick /bin/zsh or /bin/bash, got {v}"
        );
        // Windows CI 修复(2026-08-25):Windows 兜底链是 pwsh.exe(查 PATH)
        // → powershell.exe(裸名保底),两平台链成员完全不同,分开断言。
        #[cfg(windows)]
        assert!(
            is_powershell_name(&v),
            "resolve_shell on Windows must fall back to pwsh/powershell, got {v}"
        );
    }

    #[test]
    fn resolve_shell_treats_empty_shell_as_unset() {
        // $SHELL="" is a documented edge case (some CI runners set it
        // to an empty string). resolve_shell must NOT return "" —
        // it should fall through to the filesystem / /bin/bash.
        let _guard = ENV_LOCK.lock();
        let _env = EnvGuard::set(&[("SHELL", Some(""))]);
        let v = resolve_shell();
        assert!(!v.is_empty(), "resolve_shell must not return empty string");
        #[cfg(not(windows))]
        assert!(
            v == "/bin/zsh" || v == "/bin/bash",
            "resolve_shell should pick /bin/zsh or /bin/bash when $SHELL is empty, got {v}"
        );
        #[cfg(windows)]
        assert!(
            is_powershell_name(&v),
            "resolve_shell on Windows must fall back to pwsh/powershell when $SHELL is empty, got {v}"
        );
    }

    // —— shell_exec_args / is_powershell_name(Windows 移植 Phase 1d)——
    //
    // Windows 分支在 macOS host 上无法跑真 PowerShell,因此判定逻辑全部
    // 做成纯函数(文件名判定),在这里锁参数形态分派。

    #[test]
    fn shell_exec_args_uses_per_shell_no_rc_flag() {
        // 2026-09-11(H2):`-f` 只对 zsh 是 no-rc;bash 的 `-f` = noglob
        // (破坏 glob),改用 `--norc`;sh/dash/fish 仅 `-c`。
        // git-bash 的 bash.exe 也命中 bash 分支(路径/大小写/.exe 归一)。
        assert_eq!(
            shell_exec_args("/bin/zsh", "ls -la"),
            vec!["-f", "-c", "ls -la"]
        );
        assert_eq!(
            shell_exec_args("/bin/bash", "echo /bin/zs*"),
            vec!["--norc", "-c", "echo /bin/zs*"]
        );
        assert_eq!(
            shell_exec_args("C:\\Program Files\\Git\\bin\\bash.exe", "ls"),
            vec!["--norc", "-c", "ls"]
        );
        assert_eq!(shell_exec_args("sh", "ls"), vec!["-c", "ls"]);
        assert_eq!(
            shell_exec_args("/usr/local/bin/fish", "ls"),
            vec!["-c", "ls"]
        );
        // 关键回归:bash 分支**不含** `-f`(否则 glob 不展开)。
        assert!(!shell_exec_args("/bin/bash", "x").contains(&"-f".to_string()));
    }

    #[test]
    fn is_bash_name_matches_path_case_and_exe() {
        // 2026-09-11(M5):git-bash `bash.exe` 与 unix `/bin/bash` 都命中。
        for shell in [
            "bash",
            "/bin/bash",
            "BASH",
            r"C:\Program Files\Git\bin\bash.exe",
            "bash.exe",
        ] {
            assert!(is_bash_name(shell), "{shell} must be recognized as bash");
        }
        for shell in ["zsh", "pwsh", "sh", "fish", "bashful"] {
            assert!(!is_bash_name(shell), "{shell} must NOT be bash");
        }
    }

    #[test]
    fn shell_exec_args_powershell_uses_noprofile_command() {
        // 文件名判定:容忍路径前缀 / 大小写 / .exe 后缀;
        // pwsh 与 powershell 同形态。
        for shell in [
            "powershell.exe",
            "pwsh.exe",
            "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe",
            "C:\\Program Files\\PowerShell\\7\\pwsh.exe",
            "POWERSHELL.EXE",
            "pwsh",
        ] {
            assert_eq!(
                shell_exec_args(shell, "Get-Date"),
                vec![
                    "-NoProfile".to_string(),
                    "-Command".to_string(),
                    // W1.3(2026-08-25):UTF-8 prelude,防中文 Windows GBK 乱码
                    // (对齐 probe_env 的 powershell_probe_script 先例)。
                    // W1.4(2026-08-28):读侧补 $PSDefaultParameterValues ——
                    // PS 5.1 的 Get-Content 等 -Encoding 默认 Default(ANSI/GBK),
                    // 读无 BOM UTF-8 文件在 .NET 字符串层就已乱码,下游救不回。
                    "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8; $PSDefaultParameterValues['*:Encoding']='utf8'; Get-Date".to_string(),
                ],
                "powershell {shell} must use -NoProfile -Command with UTF-8 prelude"
            );
        }
    }

    #[test]
    fn shell_exec_args_git_bash_exe_stays_unix_form() {
        // git-bash 用户 resolve_shell 经 $SHELL 拿到 bash.exe —— 名字里
        // 有 .exe 但不是 PowerShell,必须走 unix 形态。2026-09-11(H2):
        // bash 用 `--norc`(不是 `-f`——bash 的 `-f` 是 noglob)。
        assert_eq!(
            shell_exec_args("C:\\Program Files\\Git\\bin\\bash.exe", "ls"),
            vec!["--norc", "-c", "ls"],
            "git-bash bash.exe is not PowerShell — unix arg form (bash --norc)"
        );
        assert_eq!(
            shell_exec_args("sh.exe", "ls"),
            vec!["-c", "ls"],
            "sh.exe is not PowerShell — unix arg form (sh has no rc flag)"
        );
    }

    #[test]
    fn find_executable_on_path_in_finds_file() {
        // 纯函数:macOS host 上用 tempdir 模拟 `;` 分隔 PATH 的查找。
        let dir = tempfile::tempdir().expect("tempdir");
        let bin = dir.path().join("pwsh.exe");
        std::fs::write(&bin, b"").expect("write");
        let path_env = format!("C:\\Windows;{}", dir.path().display());
        let found = find_executable_on_path_in("pwsh.exe", &path_env);
        assert_eq!(found, Some(bin.to_string_lossy().into_owned()));
        assert_eq!(find_executable_on_path_in("missing.exe", &path_env), None);
    }

    #[test]
    fn find_executable_on_path_in_skips_empty_dirs_and_dirs_themselves() {
        // 空段跳过;PATH 段指向目录本身(同名目录而非文件)不命中。
        let dir = tempfile::tempdir().expect("tempdir");
        let sub = dir.path().join("pwsh.exe");
        std::fs::create_dir(&sub).expect("mkdir");
        let path_env = format!(";{}", dir.path().display());
        assert_eq!(find_executable_on_path_in("pwsh.exe", &path_env), None);
    }

    #[test]
    fn find_executable_on_path_in_strips_quotes_around_dirs() {
        // Minor-3(review 2026-08-24):Windows PATH 段可以整体带引号
        // (`"C:\Program Files\PowerShell\7";...`,含空格路径的常见写法),
        // 不剥引号时 join 出的候选路径永远 is_file=false,pwsh 查找
        // 会静默 miss 落 powershell.exe 兜底。
        let dir = tempfile::tempdir().expect("tempdir");
        let bin = dir.path().join("pwsh.exe");
        std::fs::write(&bin, b"").expect("write");
        // 第一段必须是「带引号但磁盘上不存在」的目录:Windows CI 修复
        // (2026-08-25)—— 此前用真实的 `C:\Program Files\PowerShell\7`,
        // 在装有 pwsh 的 Windows runner 上第一段就命中真 pwsh.exe,
        // 断言落到错误候选。换成保证不存在的路径,第一段稳定 miss。
        let path_env = format!(
            "\"C:\\kaya-definitely-missing-dir\\PowerShell\\7\";\"{}\"",
            dir.path().display()
        );
        let found = find_executable_on_path_in("pwsh.exe", &path_env);
        assert_eq!(found, Some(bin.to_string_lossy().into_owned()));
    }

    #[test]
    fn powershell_probe_script_matches_posix_output_schema() {
        // 输出契约锁:PS 脚本必须产出与 POSIX 脚本一致的 8 个 key 行 +
        // `# Environment` 头,缺字段降级 <unknown>,强制 UTF-8 输出。
        let script = powershell_probe_script(
            "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe",
        );
        for marker in [
            "# Environment",
            "- OS:",
            "- Hostname:",
            "- User:",
            "- Home:",
            "- Shell:",
            "- CWD (locked root):",
            "- Date:",
            "- kaya:",
            "<unknown>",
            "OutputEncoding",
        ] {
            assert!(
                script.contains(marker),
                "powershell probe script missing schema marker: {marker}"
            );
        }
        // shell 路径拼进 `- Shell:` 行(对应 POSIX 的 ${SHELL})。
        assert!(script.contains("powershell.exe"), "shell path embedded");
    }

    #[test]
    fn powershell_probe_script_escapes_single_quotes_in_shell_path() {
        // 防御:shell 路径含单引号时按 PowerShell 规则 '' 转义,
        // 不能拼出语法错误的脚本。
        let script = powershell_probe_script("C:\\we'ird\\pwsh.exe");
        assert!(script.contains("we''ird"), "single quote must be doubled");
    }

    // —— windows_registry_path 纯函数核心(W1.2,2026-08-25)——

    #[test]
    fn merge_windows_path_machine_then_user_dedupes() {
        let merged = merge_windows_path(
            Some(r"C:\Windows\system32;C:\Windows;C:\Program Files\nodejs"),
            Some(r"C:\Users\a\AppData\Roaming\npm;c:\program files\nodejs"),
        );
        // Machine 在前、User 在后;大小写不敏感去重;保序。
        assert_eq!(
            merged,
            r"C:\Windows\system32;C:\Windows;C:\Program Files\nodejs;C:\Users\a\AppData\Roaming\npm"
        );
    }

    #[test]
    fn merge_windows_path_skips_empty_and_quoted_segments() {
        let merged =
            merge_windows_path(Some(r#""C:\Program Files\PowerShell\7";;C:\Windows"#), None);
        assert_eq!(merged, r"C:\Program Files\PowerShell\7;C:\Windows");
    }

    #[test]
    fn merge_windows_path_entries_keeps_primary_first_and_dedups_case_insensitive() {
        // 快照条目全量保留在前;注册表 extras 追加;大小写不敏感去重。
        let merged = merge_windows_path_entries(
            r"C:\Users\a\.nvm\bin;C:\TOOLS",
            r"C:\Windows;C:\tools;C:\Program Files\nodejs",
        );
        assert_eq!(
            merged,
            r"C:\Users\a\.nvm\bin;C:\TOOLS;C:\Windows;C:\Program Files\nodejs"
        );
        // 空段丢弃;extra 全重复时结果 == primary。
        assert_eq!(
            merge_windows_path_entries("C:\\A;;C:\\B", "C:\\A"),
            r"C:\A;C:\B"
        );
        // primary 为空串时结果 == extra 的有效段。
        assert_eq!(merge_windows_path_entries("", r"C:\Windows"), r"C:\Windows");
    }

    #[test]
    fn expand_windows_env_vars_expands_and_preserves_unknown() {
        let lookup = |name: &str| match name {
            "SystemRoot" => Some(r"C:\Windows".to_string()),
            _ => None,
        };
        assert_eq!(
            expand_windows_env_vars(r"%SystemRoot%\system32;%MISSING%\bin;C:\tools", &lookup),
            r"C:\Windows\system32;%MISSING%\bin;C:\tools"
        );
    }

    // —— registry_env_lookup 三级查找链(2026-10-10,洞 A 修复)——

    #[test]
    fn registry_env_lookup_prefers_process_then_machine_then_user() {
        let process = HashMap::from([("SystemRoot".to_string(), r"C:\Windows".to_string())]);
        // machine / user 表的键按构建约定已转小写。
        let machine = HashMap::from([
            (
                "java_home".to_string(),
                r"C:\Program Files\Java\jdk-21".to_string(),
            ),
            ("shared".to_string(), "machine".to_string()),
        ]);
        let user = HashMap::from([("shared".to_string(), "user".to_string())]);
        // 进程 env 命中,大小写不敏感(查询名与键名大小写可不同)。
        assert_eq!(
            registry_env_lookup(&process, &machine, &user, "systemroot").as_deref(),
            Some(r"C:\Windows")
        );
        // 进程没有 → HKLM 表命中(查询名大小写任意)。
        assert_eq!(
            registry_env_lookup(&process, &machine, &user, "JAVA_HOME").as_deref(),
            Some(r"C:\Program Files\Java\jdk-21")
        );
        // HKLM 优先于 HKCU。
        assert_eq!(
            registry_env_lookup(&process, &machine, &user, "shared").as_deref(),
            Some("machine")
        );
        // 三级全 miss → None(展开保留字面 %NAME%,fail-safe)。
        assert_eq!(registry_env_lookup(&process, &machine, &user, "NOPE"), None);
    }

    #[test]
    fn expand_windows_env_vars_uses_registry_chain_for_registry_only_vars() {
        // 洞 A 回归锁:Machine PATH 惯用 %SystemRoot%\system32,
        // %JAVA_HOME% 这类只在注册表定义的变量,旧实现(lookup 只查
        // 进程 env)保留字面死段 —— Windows PATH 搜索不展开环境变量,
        // curl/java 在 kaya 里不可见。三级链后注册表内变量也能展开。
        let process = HashMap::new();
        let machine = HashMap::from([
            ("systemroot".to_string(), r"C:\Windows".to_string()),
            ("java_home".to_string(), r"C:\Java\jdk-21".to_string()),
        ]);
        let user = HashMap::new();
        let lookup = |name: &str| registry_env_lookup(&process, &machine, &user, name);
        assert_eq!(
            expand_windows_env_vars(r"%SystemRoot%\system32;%JAVA_HOME%\bin;C:\tools", &lookup),
            r"C:\Windows\system32;C:\Java\jdk-21\bin;C:\tools"
        );
    }

    #[test]
    fn windows_registry_path_tolerates_multi_sz_tripwire() {
        // 洞 B(2026-10-10):Path 被第三方工具写成 REG_MULTI_SZ 时
        // get_value::<String> 失败,旧实现整个 hive 静默返回 None →
        // 两个调用点回落 boot 快照冻结且无任何日志。注册表真读只在
        // Windows 编译,源码 tripwire 锁类型分流的存在(搜索范围限定
        // 在两段生产代码内 —— 规避匹配到本测试自身字符串字面量的
        // 自匹配缺陷)。
        let src = include_str!("env.rs");
        let start = src
            .find("fn read_environment_hive(")
            .expect("read_environment_hive not found");
        // 终点取非 Windows stub 的 cfg 行 —— read_environment_hive 与
        // windows_registry_path 两段生产代码都在它之前,测试模块在其后。
        let end = src[start..]
            .find("#[cfg(not(windows))]")
            .map(|o| start + o)
            .expect("non-windows stub not found");
        let body = &src[start..end];
        assert!(
            body.contains("RegType::REG_MULTI_SZ"),
            "read_environment_hive 必须按 RegValue 类型分流容忍 REG_MULTI_SZ \
             (`;` join)—— 否则该形态的 Path 值让整个 hive 静默丢失(洞 B)"
        );
        assert!(
            body.contains("RegType::REG_EXPAND_SZ"),
            "read_environment_hive 必须继续读 REG_EXPAND_SZ(Machine PATH 的惯用类型)"
        );
        assert!(
            body.contains("registry_env_lookup("),
            "windows_registry_path 的 %VAR% 展开必须走三级查找链(洞 A)"
        );
    }

    #[test]
    fn non_empty_merged_path_empty_merge_returns_none() {
        // 键存在但内容为空 / 只含空段:merge 得空串,出口判定必须
        // 返回 None —— Some("") 会让调用方 cmd.env("PATH", "")
        // 把子进程 PATH 清空(final review 修复波,2026-08-25)。
        assert_eq!(non_empty_merged_path(merge_windows_path(None, None)), None);
        assert_eq!(
            non_empty_merged_path(merge_windows_path(Some(""), Some(";;"))),
            None
        );
        assert_eq!(
            non_empty_merged_path(merge_windows_path(Some(r"C:\Windows"), None)),
            Some(r"C:\Windows".to_string())
        );
    }

    // ─── path_entry_case_insensitive(2026-09-07 review D1)────────────────

    /// Windows 进程环境块里 PATH 键约定为混合大小写 `Path`
    /// (std::env::vars() 保留原始大小写)—— 大小写敏感的
    /// `HashMap::get("PATH")` 在真机 Windows 上静默 miss(review D1:
    /// pty_tauri.rs 曾用它查快照 PATH,「快照 primary」合成分支整体失效
    /// 而全部测试仍绿)。查找必须大小写不敏感,且返回原始键名供回写。
    #[test]
    fn path_entry_case_insensitive_matches_windows_mixed_case_path() {
        let env = HashMap::from([("Path".to_string(), r"C:\A;C:\B".to_string())]);
        let (k, v) = path_entry_case_insensitive(&env).expect("`Path` 键必须命中");
        // 返回原始键名:回写时覆盖同一个键,不会产生 `Path`/`PATH` 双键。
        assert_eq!(k, "Path");
        assert_eq!(v, r"C:\A;C:\B");
    }

    #[test]
    fn path_entry_case_insensitive_matches_any_casing() {
        for key in ["PATH", "path", "PaTh"] {
            let env = HashMap::from([(key.to_string(), "x".to_string())]);
            assert_eq!(
                path_entry_case_insensitive(&env).map(|(k, _)| k),
                Some(key),
                "键 {key} 必须命中"
            );
        }
    }

    #[test]
    fn path_entry_case_insensitive_returns_none_without_path() {
        let env = HashMap::from([("HOME".to_string(), "/u".to_string())]);
        assert_eq!(path_entry_case_insensitive(&env), None);
        assert_eq!(path_entry_case_insensitive(&HashMap::new()), None);
    }
}
