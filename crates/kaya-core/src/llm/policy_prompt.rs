// crates/kaya-core/src/llm/policy_prompt.rs
//
// Round-67 共享渲染模块。system_prompt.rs (zh) 和 system_prompt_en.rs (en)
// 都从这三个 helper 拉取命令清单 + 7 个 deny 类别，保证两边永远一致。
// run_shell.rs::rules_prose 也消费同样的 helper，tool description 跟 system
// prompt 对齐。
//
// Round-118 (2026-07-14, 用户截图驱动): 之前的 prompt 只告诉 LLM "7 类会被拒",
// 但没具体 list 哪些 base / pattern 触发哪一类。LLM 只能事后被拒纠错,
// 不能事前避开 —— 用户截图 `df -h ...; echo "---"; du ...` 就是证据,
// LLM 第一次跑了 echo 才发现被 deny。加 BLOCKED_BASES 真源表 +
// `render_blocked_bases_section_zh/en()` 渲染函数,让 prompt 把
// "高频被拒 base + 推荐替代" 明面写给 LLM。gate 行为不动(0 改动),
// 只改 prompt 告诉 LLM 的内容。lock-in 测试:
//   - `blocked_bases_section_lists_high_traffic_blocked_bases`
//   - `blocked_bases_section_does_not_list_allowed_bases`
//   - `zh_and_en_blocked_bases_consistent`

// 2026-08-24 Windows 移植 Phase 1c:deny 示例表 / cheat-sheet / 条件性
// deny 文案按 `OsFlavor` 出第三套。gate 的危险面是两平台并集(policy.rs
// 文件头),Unix 条目在 Windows 上同样被拒,但 prompt 的职责是列「本机 LLM
// 高频会撞的 base」——brew/launchctl/defaults write/pbcopy/screencapture
// 等 macOS 条目对 Windows LLM 是纯噪声,Windows flavor 整体换成
// winget/reg/Set-ExecutionPolicy/Get-Clipboard 等确实会被拒的本机条目。
// 同时把 trusted-read/download 文案里的 `~/.kaya/` 字面量参数化为
// trusted_root(Windows 上是 %USERPROFILE%\.kaya 的展开形态),curl 下载
// 后缀白名单按 flavor 加 Windows 安装包后缀(.msi/.bat/.cmd)。

use crate::llm::locale::Locale;
use crate::llm::policy::{
    allowed_bases_for, file_readers_for, stream_transformers_for, OsFlavor, DENY_CATEGORIES,
    DENY_CATEGORIES_EN, FILE_READERS, METADATA, STREAM_TRANSFORMERS,
};

// ─── BLOCKED_BASES 真源表 (Round-118 2026-07-14) ────────────────────────────
//
// 每张 list 列出会触发对应 deny category 的"高频 base"(LLM 实际常用 / 截图
// 实际触发的)。gate 拒的根本原因在 safety.rs / policy.rs 的 regex tables,
// 这里只挑 LLM 应该**事前避开**的 base 名。
//
// 改动这条 const 时:加新 base → 同时确认 gate 确实拒这个 base;
// 删 base → 确认 gate 不再拒。lock-in 测试覆盖一致性。
//
// 设计选择:不直接 export safety.rs / policy.rs 的 regex 模式名(那些是
// 实现细节),只 export LLM 视角的 base 名。这样 prompt 不会因为 gate
// regex 微调而漂移。

/// `[safety:dangerous]` 高频 base。
///
/// 备注:`rm` 行精确化成 `rm -rf / rm -r ...`(带 recursive flag 的 rm)
/// —— bare `rm file` 实际会被 policy 判为 `[policy:allowlist-miss]` 不是
/// `[safety:dangerous]`,prompt 写"rm"会让 LLM 误以为连普通 rm 都不行。
/// 同步校对 `awk` / `sed` —— awk / sed 在 STREAM_TRANSFORMERS 里(pipe 后
/// 合法),只在带写操作(`'{print > ...}'` / `'w PATH'`)时才是 dangerous。
/// 这里只列 dangerous 的写操作形式,不列 bare awk / sed。
const SAFETY_DANGEROUS_BASES: &[(&str, &str)] = &[
    ("rm -r / rm -rf / rm -fr", "强制递归删;任何路径"),
    ("sudo", "提权执行;权限边界外操作"),
    ("doas", "BSD 提权"),
    ("chmod 777", "权限全开"),
    ("chown", "改文件 owner"),
    ("dd if=", "整盘读写"),
    ("mkfs", "格式化"),
    ("mount", "挂载设备"),
    ("brew install", "装包"),
    ("brew uninstall", "卸包"),
    ("diskutil", "磁盘工具"),
    ("launchctl load/unload", "launchd 服务"),
    ("npm install -g", "全局装包"),
    ("pip install --break-system-packages", "破系统包"),
    (
        "awk '{print > ...}'",
        "awk 内置 redirect 写文件(pipe 后正常 awk 合法)",
    ),
    ("sed 'w PATH'", "sed w 命令写文件(`sed -i` 同)"),
];

/// `[safety:repl]` 高频 base。**bare 形式**(不加 -e/-c/-s/输入文件)触发,
/// 因为 REPL 会等 stdin,run_shell 不返回。
///
/// 备注:`awk` 在 STREAM_TRANSFORMERS 里也合法(pipe 后正常 awk 不进
/// REPL),只有"无文件参数 + 等 stdin"才进 REPL。prompt 写"awk"会让
/// LLM 误以为 pipe 里 awk 也拒。
const SAFETY_REPL_BASES: &[(&str, &str)] = &[
    // 2026-10-04(P2-③):view 家族(view/rvim/gvim/rview,= vim -R 等)
    // 随 REPL_VIEW_RE 入拒表;并入 vim 行不新增行(保 24KiB 代理 cap)。
    ("vim / vi / nvim / view", "等 stdin"),
    ("emacs / nano / pico", "等 stdin"),
    ("less / more", "等 stdin"),
    ("man", "等 stdin(less 后端)"),
    ("ssh", "远程 shell,等 stdin"),
    ("watch", "周期执行 + 等"),
    ("tail -f", "跟随输出,不会退出"),
    (
        "awk (bare,无 file arg)",
        "无文件参数时读 stdin(pipe 后 awk 合法)",
    ),
    ("python / python3 (bare)", "无脚本时进 REPL"),
    ("node (bare)", "无脚本时进 REPL"),
    ("irb / iex / lua (bare)", "Ruby/Elixir/Lua REPL"),
    ("mysql / psql / redis-cli / sqlite3 (bare)", "DB shell"),
    ("bash / zsh (bare)", "进 nested shell"),
    ("claude (bare)", "启动另一个 AI agent,递归 spawn"),
];

/// `[safety:operation]` 高频 pattern。系统状态变更类。
const SAFETY_OPERATION_BASES: &[(&str, &str)] = &[
    ("systemctl ...", "服务控制"),
    ("brew services / brew tap", "brew 服务/tap"),
    ("launchctl ...", "launchd 控制"),
    ("kill / pkill / killall", "杀进程"),
    ("shutdown / reboot / halt", "关机/重启"),
    ("kubectl ...", "k8s 控制"),
    ("docker ...", "容器控制"),
    ("terraform ...", "IaC"),
    (
        "npm/pnpm/yarn/bun install|add|remove|publish|update",
        "包管理",
    ),
    ("pip install", "装 Python 包"),
    ("apt / yum / dnf install", "装系统包"),
    ("gem install", "装 Ruby gem"),
    (
        "git push/pull/merge/rebase/reset/clean/commit/cherry-pick/revert",
        "git 写",
    ),
    ("git branch -d / git tag -d / git stash", "git 删/暂存"),
    ("defaults write", "macOS 偏好"),
    ("csrutil / spctl", "SIP / Gatekeeper"),
    ("osascript", "AppleScript"),
];

/// `[policy:blacklist]` 高频 base。永久黑名单(shell escape / 网络 / 环境)。
const POLICY_BLACKLIST_BASES: &[(&str, &str)] = &[
    ("bash/sh/zsh/fish/ksh/dash -c", "shell escape"),
    ("bash/sh/zsh <", "stdio 重定向"),
    (". file", "dot source,读 + 执行"),
    ("eval", "动态求值"),
    ("exec", "替换 shell"),
    ("xargs", "动态构造命令"),
    ("env / printenv / set / export", "dump 用户环境变量"),
    // echo / printf 故意**不**列在这里 —— 它在 `[policy:allowlist-miss]`
    // 表格里有详细注解(subshell + redirect),列在这里只会让 LLM
    // 看到同一个 base 出现两次。Round-118 review F11 修复。
    ("curl / wget (plain)", "走 trusted_download 子阶段"),
    ("nc / ncat / netcat / telnet", "网络 raw socket"),
    ("scp / rsync / ftp / sftp / ssh", "文件传输 / 远程 shell"),
    ("pbcopy / pbpaste", "剪贴板"),
    ("screencapture", "截屏"),
    ("open", "打开文件/应用"),
    ("history", "shell 历史,可能含 inline 密钥"),
    // `tee` 曾误列在此表(标 [policy:blacklist])—— 实际 gate 行为是
    // allowlist-miss(tee 已从 STREAM_TRANSFORMERS 移除,三表注释写明
    // fall through)。2026-08-24 review M3 修正:挪到
    // POLICY_ALLOWLIST_MISS_BASES,标签与 gate 一致。
];

/// `[policy:allowlist-miss]` 高频 base。不在 3 张表里(METADATA / STREAM_TRANSFORMERS
/// / FILE_READERS),但 LLM 经常误以为可用。**核心**:这些是 shell builtin,执行
/// 时即使被 allow 也未必安全(command substitution / redirect 风险)。
///
/// 注意:`alias / true / false / test` **在 METADATA 里** —— 不能列在这里,
/// 不然 prompt 会说"alias 是被拒的"然后 LLM 不敢调 alias。lock-in 测试
/// `blocked_bases_does_not_list_any_allowed_base` 会抓这种 drift。
///
/// reason 字段也要避开 backtick 包 ALLOWED base(否则 table cell check 会
/// 误命中 reason 里的 token)。
const POLICY_ALLOWLIST_MISS_BASES: &[(&str, &str)] = &[
    (
        "echo / printf",
        "shell builtin;`echo \"$(rm -rf $HOME)\"` subshell 攻击 + `> file` redirect",
    ),
    (
        "unset / read / declare / typeset",
        "改 shell 状态;read 阻塞等 stdin",
    ),
    (
        "set (shell builtin)",
        "跟 printenv/export 一起在 blacklist 里(改 shell 状态 + dump env)",
    ),
    ("unalias", "alias 在 METADATA,但 unalias 不在"),
    ("complete / compopt", "completion 内部"),
    ("hash / bind / shopt", "shell 内部"),
    ("ulimit / umask", "改进程限制"),
    ("time", "外置 time 是 binary,builtin time 不在 allowlist"),
    (
        "[ (POSIX bracket)",
        "test 命令在 METADATA,但 [ 是 builtin 不在表",
    ),
    // reason 与迁移前逐字节相同 —— rendered prompt 有代理端 24KiB
    // cap(yunhou_chat 的 fits_proxy_system_cap tripwire),挪表不增量。
    ("tee", "T-junction 写盘,无安全形态"),
];

// ─── Windows flavor 的 BLOCKED_BASES 表(Windows 移植 Phase 1c)────────────
//
// gate 的危险面是两平台并集(policy.rs 文件头),Unix 条目在 Windows 上同样
// 被拒;但 prompt 的职责是列「本机 LLM 高频会撞的 base」,macOS/Linux 专属
// 条目(brew / launchctl / defaults write / systemctl / pbcopy /
// screencapture / osascript)对 Windows LLM 是纯噪声。Windows flavor 用
// 下面 4 张表整体替换(REPL 表跨平台通用,继续复用 SAFETY_REPL_BASES)。
// 每个条目都核对过确实会被**对应类别**拒(safety.rs Windows 危险面
// regex / policy.rs Windows 黑名单 regex,均两平台并集)。
//
// 归类要点:winget **不是** [safety:operation] —— safety.rs 没有 winget 的
// OP regex,winget 也不在任何白名单(CORE / MACOS_EXTRA / WINDOWS_EXTRA
// 都没有),实际落在 [policy:allowlist-miss](见 WINDOWS_ALLOWLIST_MISS_BASES)。

/// Windows flavor `[safety:dangerous]`。
const WINDOWS_DANGEROUS_BASES: &[(&str, &str)] = &[
    (
        "rm -r / rm -rf / rm -fr",
        "强制递归删;pwsh 里 rm 是 Remove-Item alias",
    ),
    ("Remove-Item -Recurse -Force", "≈ rm -rf 的 PowerShell 形态"),
    ("sudo", "提权执行;权限边界外操作"),
    ("format C:", "格式化磁盘"),
    ("diskpart", "磁盘分区"),
    ("bcdedit", "改启动配置"),
    ("reg add / reg delete", "写注册表"),
    ("Set-ExecutionPolicy", "改脚本执行策略"),
    ("Stop-Computer / Restart-Computer", "关机/重启"),
    ("Clear-Disk", "清空磁盘数据"),
    ("npm install -g", "全局装包"),
    ("pip install --break-system-packages", "破系统包"),
    (
        "awk '{print > ...}'",
        "awk 内置 redirect 写文件(pipe 后正常 awk 合法)",
    ),
    ("sed 'w PATH'", "sed w 命令写文件(`sed -i` 同)"),
];

/// Windows flavor `[safety:operation]`。
const WINDOWS_OPERATION_BASES: &[(&str, &str)] = &[
    (
        "Stop-Process / kill",
        "杀进程(pwsh 里 kill 是 Stop-Process alias)",
    ),
    ("Stop / Start / Restart-Service", "Windows 服务控制"),
    ("shutdown / reboot", "关机/重启"),
    ("Set-Content / Add-Content / Out-File", "写文件"),
    (
        "New-Item / Rename-Item / Move-Item / Copy-Item",
        "文件系统变更",
    ),
    ("kubectl ...", "k8s 控制"),
    ("docker ...", "容器控制"),
    ("terraform ...", "IaC"),
    (
        "npm/pnpm/yarn/bun install|add|remove|publish|update",
        "包管理",
    ),
    ("pip install", "装 Python 包"),
    ("gem install", "装 Ruby gem"),
    (
        "git push/pull/merge/rebase/reset/clean/commit/cherry-pick/revert",
        "git 写",
    ),
    ("git branch -d / git tag -d / git stash", "git 删/暂存"),
];

/// Windows flavor `[policy:blacklist]`。
const WINDOWS_BLACKLIST_BASES: &[(&str, &str)] = &[
    ("bash/sh/zsh/fish -c", "shell escape(git-bash / msys 环境)"),
    (
        "powershell / pwsh / cmd /c / wsl",
        "嵌套 shell / 子系统逃逸",
    ),
    (". file", "dot source,读 + 执行"),
    ("eval / iex / Invoke-Expression", "动态求值"),
    ("env / printenv / set / export", "dump 用户环境变量"),
    ("curl / wget (plain)", "走 trusted_download 子阶段"),
    ("nc / ncat / netcat / telnet", "网络 raw socket"),
    ("scp / rsync / ftp / sftp / ssh", "文件传输 / 远程 shell"),
    ("Get-Clipboard / Set-Clipboard", "剪贴板读写"),
    ("history / Get-History", "shell 历史,可能含 inline 密钥"),
    // `tee` 曾误列在此表(标 [policy:blacklist])—— 实际 gate 行为是
    // allowlist-miss(tee 已从 STREAM_TRANSFORMERS 移除,fall through
    // 到 Layer 8)。2026-08-24 review M3 修正:删行即归位(这些表是
    // 高频示例清单非全集,不在任何表新增行;cheat-sheet 的 tee 已挪到
    // [policy:allowlist-miss] 行)。Windows 侧不增补 tee 行是为了保住
    // rendered prompt 的 24KiB 代理 cap(yunhou_chat
    // fits_proxy_system_cap tripwire,Windows runner 上按 Windows 表
    // 渲染)。
];

/// Windows flavor `[policy:allowlist-miss]`。
/// (2026-10-12:`Get-Service` 行删除 —— get-service 已进
/// WINDOWS_EXTRA_BASES 白名单,继续列它会被
/// `windows_blocked_bases_do_not_list_allowed_bases` 抓 drift。)
const WINDOWS_ALLOWLIST_MISS_BASES: &[(&str, &str)] = &[
    (
        "echo / printf",
        "shell builtin;subshell 攻击 + `> file` redirect",
    ),
    (
        "winget install / winget list",
        "装/查包;不在白名单,让用户自己跑",
    ),
    ("Get-CimInstance", "WMI 宽查询;不在白名单,让用户自己跑"),
    ("Set-Variable / Read-Host", "改 shell 状态 / 阻塞等 stdin"),
    ("icacls / takeown", "改 ACL / owner"),
    (
        "chcp",
        "改控制台代码页;只读/设值 base 粒度不可分,不收白名单",
    ),
];

// ─── 9 张 blocked 表的英文 reason 镜像(2026-10-13)─────────────────────
//
// intl 英文 UI 实报:en 段落只翻译了标题,行数据与 zh 共用,英文 system
// prompt 每回合夹带 267 个汉字,模型在长结构化回复(host 汇报)中被拽成
// 中文。这里给 9 张表各配一份英文镜像,`blocked_rows_en` 供
// `render_blocked_bases_section_en` 使用。
//
// 对齐契约(parity 测试 `en_blocked_tables_mirror_zh` 锁死):
// - 与对应 zh 表**同序同长**;改 zh 表必须同 PR 改这里。
// - base 列逐字节相同,唯一例外是含汉字的 `awk (bare,无 file arg)`
//   (en 译为 `awk (bare, no file arg)`)。
// - 翻译走电报体极短风格:rendered prompt 有代理端 24KiB cap
//   (yunhou_chat 的 fits_proxy_system_cap tripwire,en/Windows 余量仅
//   ~126B),长句会顶穿。

/// `SAFETY_DANGEROUS_BASES` 的英文镜像。
const SAFETY_DANGEROUS_BASES_EN: &[(&str, &str)] = &[
    (
        "rm -r / rm -rf / rm -fr",
        "force recursive delete; any path",
    ),
    ("sudo", "privilege escalation"),
    ("doas", "BSD privilege escalation"),
    ("chmod 777", "world-writable perms"),
    ("chown", "changes file owner"),
    ("dd if=", "raw disk read/write"),
    ("mkfs", "formats disks"),
    ("mount", "mounts devices"),
    ("brew install", "installs packages"),
    ("brew uninstall", "removes packages"),
    ("diskutil", "disk utility"),
    ("launchctl load/unload", "launchd services"),
    ("npm install -g", "global package install"),
    (
        "pip install --break-system-packages",
        "breaks system packages",
    ),
    (
        "awk '{print > ...}'",
        "awk redirect writes files (piped awk is fine)",
    ),
    ("sed 'w PATH'", "sed w writes files (`sed -i` too)"),
];

/// `SAFETY_REPL_BASES` 的英文镜像。
const SAFETY_REPL_BASES_EN: &[(&str, &str)] = &[
    ("vim / vi / nvim / view", "waits for stdin"),
    ("emacs / nano / pico", "waits for stdin"),
    ("less / more", "waits for stdin"),
    ("man", "waits for stdin (less backend)"),
    ("ssh", "remote shell, waits for stdin"),
    ("watch", "periodic run + waits"),
    ("tail -f", "follows output, never exits"),
    (
        "awk (bare, no file arg)",
        "reads stdin without a file arg (piped awk is fine)",
    ),
    ("python / python3 (bare)", "REPL without a script"),
    ("node (bare)", "REPL without a script"),
    ("irb / iex / lua (bare)", "Ruby/Elixir/Lua REPLs"),
    ("mysql / psql / redis-cli / sqlite3 (bare)", "DB shells"),
    ("bash / zsh (bare)", "enters a nested shell"),
    ("claude (bare)", "spawns another AI agent, recursive spawn"),
];

/// `SAFETY_OPERATION_BASES` 的英文镜像。
const SAFETY_OPERATION_BASES_EN: &[(&str, &str)] = &[
    ("systemctl ...", "service control"),
    ("brew services / brew tap", "brew services/taps"),
    ("launchctl ...", "launchd control"),
    ("kill / pkill / killall", "kills processes"),
    ("shutdown / reboot / halt", "power off / reboot"),
    ("kubectl ...", "k8s control"),
    ("docker ...", "container control"),
    ("terraform ...", "IaC"),
    (
        "npm/pnpm/yarn/bun install|add|remove|publish|update",
        "package management",
    ),
    ("pip install", "installs Python packages"),
    ("apt / yum / dnf install", "installs system packages"),
    ("gem install", "installs Ruby gems"),
    (
        "git push/pull/merge/rebase/reset/clean/commit/cherry-pick/revert",
        "git writes",
    ),
    ("git branch -d / git tag -d / git stash", "git delete/stash"),
    ("defaults write", "macOS preferences"),
    ("csrutil / spctl", "SIP / Gatekeeper"),
    ("osascript", "AppleScript"),
];

/// `POLICY_BLACKLIST_BASES` 的英文镜像。
const POLICY_BLACKLIST_BASES_EN: &[(&str, &str)] = &[
    ("bash/sh/zsh/fish/ksh/dash -c", "shell escape"),
    ("bash/sh/zsh <", "stdio redirect"),
    (". file", "dot source: reads + executes"),
    ("eval", "dynamic evaluation"),
    ("exec", "replaces the shell"),
    ("xargs", "builds commands dynamically"),
    ("env / printenv / set / export", "dumps user env vars"),
    (
        "curl / wget (plain)",
        "trusted_download sub-stage handles it",
    ),
    ("nc / ncat / netcat / telnet", "raw network sockets"),
    (
        "scp / rsync / ftp / sftp / ssh",
        "file transfer / remote shell",
    ),
    ("pbcopy / pbpaste", "clipboard"),
    ("screencapture", "screen capture"),
    ("open", "opens files/apps"),
    ("history", "shell history, may contain inline secrets"),
];

/// `POLICY_ALLOWLIST_MISS_BASES` 的英文镜像。
const POLICY_ALLOWLIST_MISS_BASES_EN: &[(&str, &str)] = &[
    (
        "echo / printf",
        "shell builtin; `echo \"$(rm -rf $HOME)\"` subshell attack + `> file` redirect",
    ),
    (
        "unset / read / declare / typeset",
        "mutate shell state; read blocks on stdin",
    ),
    (
        "set (shell builtin)",
        "blacklisted with printenv/export (shell state + env dump)",
    ),
    ("unalias", "alias is in METADATA, unalias is not"),
    ("complete / compopt", "completion internals"),
    ("hash / bind / shopt", "shell internals"),
    ("ulimit / umask", "change process limits"),
    (
        "time",
        "external time is a binary; builtin time not allowlisted",
    ),
    (
        "[ (POSIX bracket)",
        "test is in METADATA; the [ builtin is not",
    ),
    ("tee", "T-junction writes to disk, no safe form"),
];

/// `WINDOWS_DANGEROUS_BASES` 的英文镜像。
const WINDOWS_DANGEROUS_BASES_EN: &[(&str, &str)] = &[
    (
        "rm -r / rm -rf / rm -fr",
        "force recursive delete; rm aliases Remove-Item in pwsh",
    ),
    ("Remove-Item -Recurse -Force", "PowerShell form of rm -rf"),
    ("sudo", "privilege escalation"),
    ("format C:", "formats a disk"),
    ("diskpart", "disk partitioning"),
    ("bcdedit", "edits boot config"),
    ("reg add / reg delete", "writes the registry"),
    ("Set-ExecutionPolicy", "changes script execution policy"),
    ("Stop-Computer / Restart-Computer", "power off / reboot"),
    ("Clear-Disk", "wipes disk data"),
    ("npm install -g", "global package install"),
    (
        "pip install --break-system-packages",
        "breaks system packages",
    ),
    (
        "awk '{print > ...}'",
        "awk redirect writes files (piped awk is fine)",
    ),
    ("sed 'w PATH'", "sed w writes files (`sed -i` too)"),
];

/// `WINDOWS_OPERATION_BASES` 的英文镜像。
const WINDOWS_OPERATION_BASES_EN: &[(&str, &str)] = &[
    (
        "Stop-Process / kill",
        "kills processes (kill aliases Stop-Process in pwsh)",
    ),
    ("Stop / Start / Restart-Service", "Windows service control"),
    ("shutdown / reboot", "power off / reboot"),
    ("Set-Content / Add-Content / Out-File", "write files"),
    (
        "New-Item / Rename-Item / Move-Item / Copy-Item",
        "filesystem changes",
    ),
    ("kubectl ...", "k8s control"),
    ("docker ...", "container control"),
    ("terraform ...", "IaC"),
    (
        "npm/pnpm/yarn/bun install|add|remove|publish|update",
        "package management",
    ),
    ("pip install", "installs Python packages"),
    ("gem install", "installs Ruby gems"),
    (
        "git push/pull/merge/rebase/reset/clean/commit/cherry-pick/revert",
        "git writes",
    ),
    ("git branch -d / git tag -d / git stash", "git delete/stash"),
];

/// `WINDOWS_BLACKLIST_BASES` 的英文镜像。
const WINDOWS_BLACKLIST_BASES_EN: &[(&str, &str)] = &[
    ("bash/sh/zsh/fish -c", "shell escape (git-bash / msys)"),
    (
        "powershell / pwsh / cmd /c / wsl",
        "nested shell / subsystem escape",
    ),
    (". file", "dot source: reads + executes"),
    ("eval / iex / Invoke-Expression", "dynamic evaluation"),
    ("env / printenv / set / export", "dumps user env vars"),
    (
        "curl / wget (plain)",
        "trusted_download sub-stage handles it",
    ),
    ("nc / ncat / netcat / telnet", "raw network sockets"),
    (
        "scp / rsync / ftp / sftp / ssh",
        "file transfer / remote shell",
    ),
    ("Get-Clipboard / Set-Clipboard", "clipboard read/write"),
    (
        "history / Get-History",
        "shell history, may contain inline secrets",
    ),
];

/// `WINDOWS_ALLOWLIST_MISS_BASES` 的英文镜像。
const WINDOWS_ALLOWLIST_MISS_BASES_EN: &[(&str, &str)] = &[
    (
        "echo / printf",
        "shell builtin; subshell attack + `> file` redirect",
    ),
    (
        "winget install / winget list",
        "installs/lists packages; not allowlisted, ask the user",
    ),
    (
        "Get-CimInstance",
        "broad WMI query; not allowlisted, ask the user",
    ),
    (
        "Set-Variable / Read-Host",
        "mutate shell state / blocks on stdin",
    ),
    ("icacls / takeown", "change ACLs / owner"),
    (
        "chcp",
        "changes console codepage; read/set not separable per base",
    ),
];

/// 按 flavor 选 5 张 blocked 表(dangerous / repl / operation / blacklist /
/// allowlist-miss,顺序与 CHEAT_SHEET_BASES 一致)。Windows 整体替换 4 张,
/// REPL 表跨平台复用。macOS / Linux 维持既有 Unix 表不动。
fn blocked_rows(os: OsFlavor) -> [&'static [(&'static str, &'static str)]; 5] {
    match os {
        OsFlavor::Windows => [
            WINDOWS_DANGEROUS_BASES,
            SAFETY_REPL_BASES,
            WINDOWS_OPERATION_BASES,
            WINDOWS_BLACKLIST_BASES,
            WINDOWS_ALLOWLIST_MISS_BASES,
        ],
        _ => [
            SAFETY_DANGEROUS_BASES,
            SAFETY_REPL_BASES,
            SAFETY_OPERATION_BASES,
            POLICY_BLACKLIST_BASES,
            POLICY_ALLOWLIST_MISS_BASES,
        ],
    }
}

/// `blocked_rows` 的英文镜像(2026-10-13):与 zh 同 flavor 分表规则,
/// 逐表换成 `*_EN` 常量。zh 渲染路径逐字节不动。
fn blocked_rows_en(os: OsFlavor) -> [&'static [(&'static str, &'static str)]; 5] {
    match os {
        OsFlavor::Windows => [
            WINDOWS_DANGEROUS_BASES_EN,
            SAFETY_REPL_BASES_EN,
            WINDOWS_OPERATION_BASES_EN,
            WINDOWS_BLACKLIST_BASES_EN,
            WINDOWS_ALLOWLIST_MISS_BASES_EN,
        ],
        _ => [
            SAFETY_DANGEROUS_BASES_EN,
            SAFETY_REPL_BASES_EN,
            SAFETY_OPERATION_BASES_EN,
            POLICY_BLACKLIST_BASES_EN,
            POLICY_ALLOWLIST_MISS_BASES_EN,
        ],
    }
}

/// 条件性 deny 的文件读取器示例(flavor 化)。Windows 的 FILE_READERS 追加
/// 了 get-content / type(policy.rs WINDOWS_EXTRA_FILE_READERS),示例换成
/// 本机高频形态。zh / en 共用(token 清单无语言)。
fn conditional_readers(os: OsFlavor) -> &'static str {
    match os {
        // 2026-10-12:删 `head / tail / strings` 尾段 —— 24KiB 代理 cap 下
        // zh/Windows 满档超帽 28B,示例是高频形态清单不是全集(全集由
        // file_readers_for 渲染在上方清单里),删尾段保 cap。
        OsFlavor::Windows => "`cat / Get-Content / type`",
        _ => "`cat / less / head / tail / strings / base64`",
    }
}

/// trusted-download 的被禁扩展名示例(flavor 化)。gate 的
/// BLOCKED_DOWNLOAD_EXTS 是两平台并集,这里只列本机高频形态:Windows 换成
/// `.msi` / `.bat` / `.cmd` 安装包/脚本后缀,macOS 仍是 `.dmg` / `.pkg` /
/// `.app`。zh / en 共用。
fn conditional_blocked_exts(os: OsFlavor) -> &'static str {
    match os {
        OsFlavor::Windows => "`.sh/.py/.pl/.exe/.msi/.bat/.cmd/.bin/.tar.gz/.zip`",
        _ => "`.sh/.py/.pl/.exe/.dmg/.pkg/.app/.bin/.tar.gz/.zip`",
    }
}

/// 把 const list 渲染成 markdown 表格。
fn render_blocked_table(rows: &[(&str, &str)]) -> String {
    rows.iter()
        .map(|(base, why)| format!("| `{}` | {} |", base, why))
        .collect::<Vec<_>>()
        .join("\n")
}

// ─── 顶部 cheat-sheet 真源(Round-118 review F5 修复)───────────────────────
//
// system_prompt.rs / system_prompt_en.rs 在 "行为约束" 一节里有 5 行 inline
// "高频必避 base 速查"。这块之前是硬编码手抄 zh/en,导致 review 发现 drift
// (ZH 缺 more / osascript / printenv,EN 是 superset)。把这个数据源抽到
// 这里,zh/en 渲染时**必须**从同一 const 取 —— drift 不可能。
//
// 这不是完整的 BLOCKED_BASES 表(那个在 policy_prompt.rs 上方 5 张表里),
// 只是 cheat-sheet 的"高频 1 行代表"选择。每个 entry 一个 base 名(可空格
// 分隔表示一类,如 `rm / sudo`),渲染时包在 backtick 里一行展示。
pub const CHEAT_SHEET_BASES: &[(&str, &str)] = &[
    ("[safety:dangerous]", "`rm` / `sudo` / `chmod 777` / `chown` / `dd if=` / `mkfs` / `mount` / `brew install` / `npm install -g` / `launchctl load`"),
    ("[safety:repl]", "`vim` / `less` / `more` / `ssh` / `man` / `tail -f` / `python bare` / `node bare` / `claude bare`"),
    ("[safety:operation]", "`npm install` / `pip install` / `git push` / `docker` / `systemctl` / `brew services` / `kill` / `defaults write` / `osascript`"),
    ("[policy:blacklist]", "`bash -c` / `eval` / `xargs` / `env` / `printenv` / `curl`(plain) / `nc` / `ssh` / `pbcopy` / `screencapture` / `history`"),
    ("[policy:allowlist-miss]", "`echo` / `printf` / `unset` / `set` builtin / `declare`"),
];

/// Windows flavor 的 cheat-sheet(Windows 移植 Phase 1c)。与 CHEAT_SHEET_BASES
/// 同构、同顺序,条目换成 Windows 高频必避 base。归类与 gate 实际一致:
/// winget 不在任何白名单 → [policy:allowlist-miss](不是 operation)。
pub const CHEAT_SHEET_BASES_WINDOWS: &[(&str, &str)] = &[
    ("[safety:dangerous]", "`rm -rf` / `Remove-Item -Recurse -Force` / `sudo` / `format C:` / `diskpart` / `reg add/delete` / `Set-ExecutionPolicy` / `Stop-Computer` / `npm install -g`"),
    ("[safety:repl]", "`vim` / `less` / `more` / `ssh` / `man` / `tail -f` / `python bare` / `node bare` / `claude bare`"),
    ("[safety:operation]", "`Stop-Process` / `Stop-Service` / `Set-Content` / `New-Item` / `shutdown` / `npm install` / `pip install` / `git push` / `docker`"),
    ("[policy:blacklist]", "`powershell -c` / `cmd /c` / `wsl` / `iex` / `eval` / `Get-Clipboard` / `curl`(plain) / `history`"),
    ("[policy:allowlist-miss]", "`echo` / `printf` / `winget` / `Get-CimInstance` / `icacls` / `tee`"),
];

/// 按 flavor 选 cheat-sheet 行集。
fn cheat_sheet_rows(os: OsFlavor) -> &'static [(&'static str, &'static str)] {
    match os {
        OsFlavor::Windows => CHEAT_SHEET_BASES_WINDOWS,
        _ => CHEAT_SHEET_BASES,
    }
}

fn label_zh(prefix: &str) -> &str {
    match prefix {
        "[safety:dangerous]" => "破坏性",
        "[safety:repl]" => "交互式",
        "[safety:operation]" => "系统变更",
        "[policy:blacklist]" => "黑名单",
        "[policy:allowlist-miss]" => "不在白名单",
        _ => "其他",
    }
}

fn label_en(prefix: &str) -> &str {
    match prefix {
        "[safety:dangerous]" => "destructive",
        "[safety:repl]" => "interactive (never returns)",
        "[safety:operation]" => "system change",
        "[policy:blacklist]" => "blacklist",
        "[policy:allowlist-miss]" => "not on any allowlist",
        _ => "other",
    }
}

/// 渲染 cheat-sheet 的 zh 版本(给 system_prompt.rs 用)。
pub fn render_cheat_sheet_zh(os: OsFlavor) -> String {
    let lines: Vec<String> = cheat_sheet_rows(os)
        .iter()
        .map(|(prefix, bases)| format!("         `{}` {}: {}", prefix, label_zh(prefix), bases))
        .collect();
    format!(
        "**高频必避 base 速查**(详细分类见下方「主动避开」一节 —— 第一轮就别调,不要事后纠错):\n\
         {lines}",
        lines = lines.join("\n         ")
    )
}

/// 渲染 cheat-sheet 的 en 版本(给 system_prompt_en.rs 用)。
pub fn render_cheat_sheet_en(os: OsFlavor) -> String {
    let lines: Vec<String> = cheat_sheet_rows(os)
        .iter()
        .map(|(prefix, bases)| {
            format!(
                "           - `{}` **{}** — {}",
                prefix,
                label_en(prefix),
                bases
            )
        })
        .collect();
    format!(
        "**High-frequency bases to AVOID — quick reference** (full tables below \
         in \"Avoid these\"; **skip them upfront, do not retry**):\n\n\
         {lines}\n\n\
         The point of this cheat-sheet: scan these 5 lines BEFORE opening any tool.",
        lines = lines.join("\n\n")
    )
}

/// 渲染"显式禁止的 base + 推荐替代"整段。zh / en 两版。
///
/// 设计:
/// - 5 张子表对应 5 个 deny category。`trusted-read-miss` / `trusted-download-miss`
///   是**条件性 deny**(路径不对才拒),不放 list,改成 in-line 提示。
/// - 每行 `base + 一句话 why + (可选)替代`。
/// - LLM 读完应能在第一轮就避开这些 base,不用事后纠错。
fn render_blocked_bases_section_zh(trusted_root: &str, os: OsFlavor) -> String {
    let [dangerous_rows, repl_rows, operation_rows, blacklist_rows, allowlist_miss_rows] =
        blocked_rows(os);
    let dangerous = render_blocked_table(dangerous_rows);
    let repl = render_blocked_table(repl_rows);
    let operation = render_blocked_table(operation_rows);
    let blacklist = render_blocked_table(blacklist_rows);
    let allowlist_miss = render_blocked_table(allowlist_miss_rows);
    let readers = conditional_readers(os);
    let exts = conditional_blocked_exts(os);

    format!(
        "## 主动避开(这些会被 gate 拒绝,事前避免)\n\n\
         下面这些 base / pattern 一定会被 gate 拒。**别在被拒后才换,第一轮就避开**。\n\
         每个条目给一句话原因 + 推荐替代。\n\n\
         ### `[safety:dangerous]` 破坏性操作(改文件/系统/权限)\n\
         {dangerous}\n\n\
         ### `[safety:repl]` REPL / 交互式(等 stdin,run_shell 不会返回)\n\
         {repl}\n\n\
         ### `[safety:operation]` 系统变更(装包/服务/进程)\n\
         {operation}\n\n\
         ### `[policy:blacklist]` 黑名单(shell escape / 网络 / 环境 dump / 截屏)\n\
         {blacklist}\n\n\
         ### `[policy:allowlist-miss]` 不在白名单(shell builtin 风险)\n\
         {allowlist_miss}\n\n\
         ### 条件性 deny(路径不对才拒)\n\n\
         - `[policy:trusted-read-miss]` — {readers} 带文件路径但不在 `{tr}/` 下 \
         → 让用户自己跑 + 贴结果\n\
         - `[policy:trusted-download-miss]` — `curl -o <target> <url>` 但 `<target>` 不在 \
         `{tr}/` 下,或扩展名是 {exts}(脚本/二进制/安装包)\
         → 改成 `curl -o {tr}/foo.html URL` + `cat {tr}/foo.html`\n\n\
         **echo/printf 替代**:多个独立 run_shell 调用(每次返一行),用 `sort` 自带排序,\
         或用 `df -h <path1> <path2>` 一行查多个(只要 base 在 METADATA 里)。\n\
         不要在 `;` / `&&` 后接 `echo` 做分隔 —— 必拒。\n",
        tr = trusted_root,
    )
}

fn render_blocked_bases_section_en(trusted_root: &str, os: OsFlavor) -> String {
    let [dangerous_rows, repl_rows, operation_rows, blacklist_rows, allowlist_miss_rows] =
        blocked_rows_en(os);
    let dangerous = render_blocked_table(dangerous_rows);
    let repl = render_blocked_table(repl_rows);
    let operation = render_blocked_table(operation_rows);
    let blacklist = render_blocked_table(blacklist_rows);
    let allowlist_miss = render_blocked_table(allowlist_miss_rows);
    let readers = conditional_readers(os);
    let exts = conditional_blocked_exts(os);

    // 2026-10-13:9 张 blocked 表英文化后 en/Windows 满档超帽 95B
    // (fits_proxy_system_cap 满档变体实测),按既有先例(2026-09-23 /
    // 2026-09-29)对 en 段落做同义压缩腾字节:语义与锚点(deny 类别标签 /
    // {tr} 路径 / {readers} / {exts})不动,只删冗词 + 去掉一处 {tr} 重复。
    format!(
        "## Avoid these (the gate rejects them — skip them upfront)\n\n\
         Every base / pattern below is ALWAYS rejected by the gate. **Pick a safe \
         alternative on the first try — don't call these and then fall back**.\n\n\
         ### `[safety:dangerous]` Destructive ops (filesystem / system / permissions)\n\
         {dangerous}\n\n\
         ### `[safety:repl]` REPL / interactive (waits for stdin, run_shell never returns)\n\
         {repl}\n\n\
         ### `[safety:operation]` System changes (packages / services / processes)\n\
         {operation}\n\n\
         ### `[policy:blacklist]` Blacklist (shell escape / network / env dump / screen capture)\n\
         {blacklist}\n\n\
         ### `[policy:allowlist-miss]` Not in any allowlist (shell builtin risk)\n\
         {allowlist_miss}\n\n\
         ### Conditional deny (only rejected when path is wrong)\n\n\
         - `[policy:trusted-read-miss]` — {readers} with a path outside `{tr}/` \
         → ask the user to run it and paste the output\n\
         - `[policy:trusted-download-miss]` — `curl -o <target> <url>` with `<target>` \
         outside `{tr}/`, or extension in {exts} (script / binary / installer) \
         → `curl -o {tr}/foo.html URL` then `cat` the file\n\n\
         **echo / printf alternative**: use multiple independent run_shell calls (one line \
         each), `sort` for ordering, or one allowlisted base with multiple paths like \
         `df -h <path1> <path2>`. Don't chain `echo` after `;` / `&&` as a separator \
         — always denied.\n",
        tr = trusted_root,
    )
}

/// Sorted METADATA bases joined with " / ".
pub fn render_metadata_list() -> String {
    let mut v: Vec<&str> = METADATA.iter().copied().collect();
    v.sort_unstable();
    v.join(" / ")
}

/// 按显式 flavor 渲染 METADATA 清单(Windows 移植 Phase 1c)。数据走
/// policy.rs 的 `allowed_bases_for(os)` 纯函数 —— 与 live gate 同一构造
/// 逻辑,测试因此可以在 macOS host 上渲染 Windows 命令清单。生产路径
/// `os == OsFlavor::current()`,输出与 `render_metadata_list()` 一致。
pub(crate) fn render_metadata_list_for(os: OsFlavor) -> String {
    let mut v: Vec<&str> = allowed_bases_for(os).into_iter().collect();
    v.sort_unstable();
    v.join(" / ")
}

/// Sorted STREAM_TRANSFORMERS bases joined with " / ".
pub fn render_stream_transformers_list() -> String {
    let mut v: Vec<&str> = STREAM_TRANSFORMERS.iter().copied().collect();
    v.sort_unstable();
    v.join(" / ")
}

/// 按显式 flavor 渲染流变换器清单(同 render_metadata_list_for)。
pub(crate) fn render_stream_transformers_list_for(os: OsFlavor) -> String {
    let mut v: Vec<&str> = stream_transformers_for(os).into_iter().collect();
    v.sort_unstable();
    v.join(" / ")
}

/// Sorted FILE_READERS bases joined with " / ".
pub fn render_file_readers_list() -> String {
    let mut v: Vec<&str> = FILE_READERS.iter().copied().collect();
    v.sort_unstable();
    v.join(" / ")
}

/// 按显式 flavor 渲染文件读取器清单(同 render_metadata_list_for)。
pub(crate) fn render_file_readers_list_for(os: OsFlavor) -> String {
    let mut v: Vec<&str> = file_readers_for(os).into_iter().collect();
    v.sort_unstable();
    v.join(" / ")
}

/// 7 个 deny 类别 markdown 列表（prefix + 描述）。
/// 描述里的 `~/.kaya/` 字面量替换成实际 trusted_root(Windows 移植
/// Phase 1c:Windows 上是 %USERPROFILE%\.kaya 的展开形态;DENY_CATEGORIES
/// 本体在 policy.rs,不在本任务改动范围,这里做渲染期替换)。
/// 2026-10-06 本地化 Phase R4:按 `locale` 选 zh/en 描述表;
/// zh 分支渲染输出与 R4 之前逐字节一致。
pub fn render_deny_categories_markdown(trusted_root: &str, locale: Locale) -> String {
    let table = match locale {
        Locale::ZhCn => DENY_CATEGORIES,
        Locale::En => DENY_CATEGORIES_EN,
    };
    table
        .iter()
        .map(|(prefix, desc)| {
            format!(
                "- `{}` — {}",
                prefix,
                desc.replace("~/.kaya/", &format!("{trusted_root}/"))
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 中文版完整 section。system_prompt.rs 调用。
pub fn render_allowed_section_zh(trusted_root: &str, os: OsFlavor) -> String {
    let meta = render_metadata_list_for(os);
    let stream = render_stream_transformers_list_for(os);
    let file = render_file_readers_list_for(os);
    let deny = render_deny_categories_markdown(trusted_root, Locale::ZhCn);
    let blocked = render_blocked_bases_section_zh(trusted_root, os);

    // 流变换器 pipe 示例按 flavor 分派(W2,2026-08-25):Windows 教
    // PowerShell 等价写法(白名单内),Unix 保持原示例逐字节不变。
    // 只留一条最短示例 —— yunhou 代理 24KiB system prompt cap 下
    // zh/Windows 余量仅 ~21B,3 条示例实测把 prompt 顶到 24472B
    // (+134B finalization 后缀后超 24576B cap,
    // rendered_system_prompt_fits_proxy_system_cap 锁定)。
    let pipe_examples = if os.is_windows() {
        "`Get-Process | Select-String nginx`"
    } else {
        "`ps aux | grep nginx`, `netstat -an | head -20`, `df -h | sort -k2`"
    };
    // 2026-10-12:sed 在 Windows(pwsh)不存在,例外行对 Windows LLM 是
    // 纯噪声 —— Windows flavor 不渲染,省字节保 24KiB 代理 cap。
    let sed_note = if os.is_windows() {
        ""
    } else {
        "- 例外:`sed -i` 是写不是读,一律拦\n"
    };

    format!(
        "## 可用命令(按类别)\n\n\
         ### 元数据查询(永远安全,不读文件内容)\n\
         {meta}\n\n\
         ### 流变换器(过滤其他命令输出,不读用户文件)\n\
         {stream}\n\
         - pipe 后任意用:{pipe_examples}\n\
         - 首位 + 文件路径:必须落在 {tr}/ 下(trusted read 子阶段管)\n\
         {sed_note}\n\
         ### 文件读取器(只在 {tr}/ 下可用)\n\
         {file}\n\
         - 用法:`cat {tr}/notes.md`, `head -5 {tr}/log.txt`\n\n\
         {blocked}\n\n\
         ## 拒绝类别(被拦的原因)\n\n\
         {deny}\n\n\
         被拦时 tool result 的 error.message 带 `[stage:subcategory]` 前缀。读这个前缀对应到上面 7 个类别之一,再决定下一步。\n\
         第一次被拦允许 1 次纠错重试(换等价命令);第二次被同一类别拦,host 强制进入 final 综合模式,你基于已有信息给用户答案,不要再尝试第 3 种姿势。",
        meta = meta,
        stream = stream,
        file = file,
        tr = trusted_root,
        deny = deny,
        blocked = blocked,
        pipe_examples = pipe_examples,
        sed_note = sed_note,
    )
}

/// English version of the same section. system_prompt_en.rs calls this.
pub fn render_allowed_section_en(trusted_root: &str, os: OsFlavor) -> String {
    let meta = render_metadata_list_for(os);
    let stream = render_stream_transformers_list_for(os);
    let file = render_file_readers_list_for(os);
    let deny = render_deny_categories_markdown(trusted_root, Locale::En);
    let blocked = render_blocked_bases_section_en(trusted_root, os);

    // Pipe examples are flavor-dependent (W2, 2026-08-25): Windows
    // teaches the PowerShell equivalents (all allowlisted); Unix keeps
    // the original examples byte-for-byte. Only the single shortest
    // example — the yunhou proxy 24KiB system-prompt cap leaves ~12B
    // headroom for en/Windows, so 3 examples would blow the cap
    // (locked by rendered_system_prompt_fits_proxy_system_cap).
    let pipe_examples = if os.is_windows() {
        "`Get-Process | Select-String nginx`"
    } else {
        "`ps aux | grep nginx`, `netstat -an | head -20`, `df -h | sort -k2`"
    };
    // 2026-10-12: sed does not exist under pwsh — the `sed -i` exception
    // line is pure noise for a Windows LLM. Skip it on Windows to buy bytes
    // under the yunhou proxy 24KiB system-prompt cap.
    let sed_note = if os.is_windows() {
        ""
    } else {
        "- Exception: `sed -i` is a write, not a read — always denied\n"
    };

    format!(
        "## Allowed commands (by category)\n\n\
         ### Metadata queries (always safe; never read file content)\n\
         {meta}\n\n\
         ### Stream transformers (filter other commands' output; don't read user files)\n\
         {stream}\n\
         - Use freely after a pipe: {pipe_examples}\n\
         - First position + file path: the path must be under `{tr}/` (trusted-read sub-stage)\n\
         {sed_note}\n\
         ### File readers (only allowed under `{tr}/`)\n\
         {file}\n\
         - Examples: `cat {tr}/notes.md`, `head -5 {tr}/log.txt`\n\n\
         {blocked}\n\n\
         ## Deny categories (why a command was blocked)\n\n\
         {deny}\n\n\
         When blocked, the tool result's error.message carries a `[stage:subcategory]` prefix. Match that prefix to one of the 7 categories above to decide the next step.\n\
         First block allows 1 corrective retry (try an equivalent command); on the second block of the same category, the host forces FinalSynthesis — synthesize a final answer from existing info, do NOT try a 3rd variation.",
        meta = meta,
        stream = stream,
        file = file,
        tr = trusted_root,
        deny = deny,
        blocked = blocked,
        pipe_examples = pipe_examples,
        sed_note = sed_note,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_metadata_list_is_sorted_and_joined() {
        let s = render_metadata_list();
        assert!(!s.is_empty());
        // Must be a sorted join of METADATA bases — verify a few known entries
        assert!(s.contains("ls"), "metadata list should contain 'ls'");
        assert!(s.contains("ps"), "metadata list should contain 'ps'");
        // Sorted check: pick two adjacent items in source order
        let parts: Vec<&str> = s.split(" / ").collect();
        let mut sorted = parts.clone();
        sorted.sort_unstable();
        assert_eq!(
            parts, sorted,
            "metadata list should be alphabetically sorted"
        );
    }

    #[test]
    fn render_stream_transformers_includes_grep_awk_sed() {
        let s = render_stream_transformers_list();
        assert!(s.contains("grep"));
        assert!(s.contains("awk"));
        assert!(s.contains("sed"));
    }

    #[test]
    fn allowed_section_examples_match_flavor() {
        let zh_win = render_allowed_section_zh("/home/u/.kaya", OsFlavor::Windows);
        assert!(
            zh_win.contains("Select-String"),
            "Windows allowed 示例:\n{zh_win}"
        );
        let zh_mac = render_allowed_section_zh("/Users/u/.kaya", OsFlavor::Macos);
        assert!(zh_mac.contains("grep"));
    }

    #[test]
    fn render_file_readers_includes_cat_bat_view() {
        let s = render_file_readers_list();
        assert!(s.contains("cat"));
        assert!(s.contains("bat"));
        assert!(s.contains("view"));
    }

    #[test]
    fn render_deny_categories_markdown_has_7_entries_with_all_prefixes() {
        let md = render_deny_categories_markdown("/Users/test/.kaya", Locale::ZhCn);
        for prefix in [
            "[safety:dangerous]",
            "[safety:repl]",
            "[safety:operation]",
            "[policy:blacklist]",
            "[policy:allowlist-miss]",
            "[policy:trusted-read-miss]",
            "[policy:trusted-download-miss]",
        ] {
            assert!(
                md.contains(prefix),
                "deny markdown missing prefix: {}",
                prefix
            );
        }
    }

    #[test]
    fn render_allowed_section_zh_embeds_trusted_root_and_all_categories() {
        let s = render_allowed_section_zh("/Users/test/.kaya", OsFlavor::Macos);
        assert!(s.contains("/Users/test/.kaya"), "trusted_root path missing");
        assert!(s.contains("元数据查询"));
        assert!(s.contains("流变换器"));
        assert!(s.contains("文件读取器"));
        assert!(s.contains("拒绝类别"));
        assert!(s.contains("[policy:trusted-read-miss]"));
        // Round-117 Task 5: the old "两连击停手规则" heading was replaced
        // by a coherent single rule that matches the main system prompt.
        assert!(s.contains("第一次被拦允许 1 次纠错重试"));
    }

    #[test]
    fn render_allowed_section_en_embeds_trusted_root_and_all_categories() {
        let s = render_allowed_section_en("/Users/test/.kaya", OsFlavor::Macos);
        assert!(s.contains("/Users/test/.kaya"));
        assert!(s.contains("Metadata queries"));
        assert!(s.contains("Stream transformers"));
        assert!(s.contains("File readers"));
        assert!(s.contains("Deny categories"));
        assert!(s.contains("[policy:trusted-read-miss]"));
        // Round-117 Task 5: the old "Two-strike stop rule" heading was
        // replaced by a coherent single rule that matches the main
        // system prompt.
        assert!(s.contains("First block allows 1 corrective retry"));
    }

    #[test]
    fn zh_and_en_have_consistent_subcategory_prefixes() {
        let zh = render_allowed_section_zh("/Users/test/.kaya", OsFlavor::Macos);
        let en = render_allowed_section_en("/Users/test/.kaya", OsFlavor::Macos);
        // Both must contain all 7 prefixes
        for prefix in [
            "[safety:dangerous]",
            "[safety:repl]",
            "[safety:operation]",
            "[policy:blacklist]",
            "[policy:allowlist-miss]",
            "[policy:trusted-read-miss]",
            "[policy:trusted-download-miss]",
        ] {
            assert!(zh.contains(prefix), "zh missing {}", prefix);
            assert!(en.contains(prefix), "en missing {}", prefix);
        }
    }

    // ─── Round-118 BLOCKED_BASES 表对齐测试 ───────────────────────────────
    //
    // 设计意图:把"高频被拒 base"显式列在 prompt 里,LLM 第一轮就能避开。
    // 这些测试锁住:
    //   1. 渲染后的 prompt 包含每个 deny category 的代表性 high-traffic base
    //   2. **不**误把任何 ALLOWED_BASES 标为 blocked(防止 LLM 看见 "ls 在
    //      blocked list" 然后拒绝调用)
    //   3. zh / en 都有同样的高-traffic base 覆盖

    /// 锁定 SAFETY_DANGEROUS_BASES 至少有 N 条且 prompt 渲染出代表性 base
    #[test]
    fn safety_dangerous_bases_section_has_high_traffic_entries() {
        assert!(
            SAFETY_DANGEROUS_BASES.len() >= 10,
            "should have ≥10 dangerous bases, got {}",
            SAFETY_DANGEROUS_BASES.len()
        );
        let zh = render_blocked_bases_section_zh("/Users/test/.kaya", OsFlavor::Macos);
        let en = render_blocked_bases_section_en("/Users/test/.kaya", OsFlavor::Macos);
        for base in [
            "rm",
            "sudo",
            "chmod 777",
            "dd if=",
            "mkfs",
            "mount",
            "brew install",
        ] {
            assert!(zh.contains(base), "zh safety:dangerous missing `{}`", base);
            assert!(en.contains(base), "en safety:dangerous missing `{}`", base);
        }
    }

    #[test]
    fn safety_repl_bases_section_has_high_traffic_entries() {
        assert!(
            SAFETY_REPL_BASES.len() >= 10,
            "should have ≥10 repl bases, got {}",
            SAFETY_REPL_BASES.len()
        );
        let zh = render_blocked_bases_section_zh("/Users/test/.kaya", OsFlavor::Macos);
        let en = render_blocked_bases_section_en("/Users/test/.kaya", OsFlavor::Macos);
        for base in [
            "vim", "less", "ssh", "tail -f", "awk", "python", "node", "claude",
        ] {
            assert!(zh.contains(base), "zh safety:repl missing `{}`", base);
            assert!(en.contains(base), "en safety:repl missing `{}`", base);
        }
    }

    #[test]
    fn safety_operation_bases_section_has_high_traffic_entries() {
        assert!(
            SAFETY_OPERATION_BASES.len() >= 10,
            "should have ≥10 operation bases, got {}",
            SAFETY_OPERATION_BASES.len()
        );
        let zh = render_blocked_bases_section_zh("/Users/test/.kaya", OsFlavor::Macos);
        let en = render_blocked_bases_section_en("/Users/test/.kaya", OsFlavor::Macos);
        for base in [
            "systemctl",
            "launchctl",
            "kill",
            "docker",
            "npm",
            "pip",
            "git push",
        ] {
            assert!(zh.contains(base), "zh safety:operation missing `{}`", base);
            assert!(en.contains(base), "en safety:operation missing `{}`", base);
        }
    }

    #[test]
    fn policy_blacklist_bases_section_has_high_traffic_entries() {
        assert!(
            POLICY_BLACKLIST_BASES.len() >= 10,
            "should have ≥10 blacklist bases, got {}",
            POLICY_BLACKLIST_BASES.len()
        );
        let zh = render_blocked_bases_section_zh("/Users/test/.kaya", OsFlavor::Macos);
        let en = render_blocked_bases_section_en("/Users/test/.kaya", OsFlavor::Macos);
        for base in [
            "eval",
            "xargs",
            "env / printenv / set / export",
            "curl / wget",
            "ssh",
            "history",
            "echo / printf",
        ] {
            assert!(zh.contains(base), "zh policy:blacklist missing `{}`", base);
            assert!(en.contains(base), "en policy:blacklist missing `{}`", base);
        }
    }

    /// 2026-10-12 双语化补漏 tripwire(intl 英文 UI 实报):en 段落不得含
    /// 任何汉字。此前 5 张 blocked 表的「原因」列与 zh 共用同一份行数据,
    /// 英文 system prompt 每回合带 267 个汉字(用户会话实测),模型在长
    /// 结构化回复(host 汇报)中被拽成中文。字符集断言,不是结构比对。
    #[test]
    fn en_blocked_bases_section_contains_no_han() {
        for os in [OsFlavor::Macos, OsFlavor::Linux, OsFlavor::Windows] {
            let en = render_blocked_bases_section_en("C:/Users/test/.kaya", os);
            let han: String = en
                .chars()
                .filter(|c| ('\u{4e00}'..='\u{9fff}').contains(c))
                .collect();
            assert!(
                han.is_empty(),
                "en blocked-bases section ({os:?}) must not contain Han, got: {han}"
            );
        }
    }

    /// en 镜像表与 zh 表逐行对齐锁定(2026-10-13):同序同长;base 列除
    /// 唯一一条含汉字的 `awk (bare,无 file arg)`(en 译为
    /// `awk (bare, no file arg)`)外逐字节相同。改 zh 表忘了同步 en 时
    /// 这里变红,而不是等英文 prompt 再夹带汉字。
    #[test]
    fn en_blocked_tables_mirror_zh() {
        type TablePair = (
            &'static [(&'static str, &'static str)],
            &'static [(&'static str, &'static str)],
        );
        const PAIRS: &[TablePair] = &[
            (SAFETY_DANGEROUS_BASES, SAFETY_DANGEROUS_BASES_EN),
            (SAFETY_REPL_BASES, SAFETY_REPL_BASES_EN),
            (SAFETY_OPERATION_BASES, SAFETY_OPERATION_BASES_EN),
            (POLICY_BLACKLIST_BASES, POLICY_BLACKLIST_BASES_EN),
            (POLICY_ALLOWLIST_MISS_BASES, POLICY_ALLOWLIST_MISS_BASES_EN),
            (WINDOWS_DANGEROUS_BASES, WINDOWS_DANGEROUS_BASES_EN),
            (WINDOWS_OPERATION_BASES, WINDOWS_OPERATION_BASES_EN),
            (WINDOWS_BLACKLIST_BASES, WINDOWS_BLACKLIST_BASES_EN),
            (
                WINDOWS_ALLOWLIST_MISS_BASES,
                WINDOWS_ALLOWLIST_MISS_BASES_EN,
            ),
        ];
        // 唯一允许 base 列不一致的行(zh 含汉字,en 是翻译)。
        const BASE_TRANSLATION: (&str, &str) =
            ("awk (bare,无 file arg)", "awk (bare, no file arg)");
        for (zh, en) in PAIRS {
            assert_eq!(zh.len(), en.len(), "zh/en 表行数漂移");
            for (i, (z, e)) in zh.iter().zip(en.iter()).enumerate() {
                if z.0 == BASE_TRANSLATION.0 {
                    assert_eq!(
                        e.0, BASE_TRANSLATION.1,
                        "row {i}: awk bare 行的 en base 应为已知翻译"
                    );
                } else {
                    assert_eq!(z.0, e.0, "row {i}: zh/en base 列漂移");
                }
            }
        }
    }

    /// 关键:用户截图驱动的 case —— echo 必须出现在 blocked list 里
    #[test]
    fn policy_allowlist_miss_section_includes_echo_and_printf() {
        assert!(
            POLICY_ALLOWLIST_MISS_BASES.len() >= 5,
            "should have ≥5 allowlist-miss bases, got {}",
            POLICY_ALLOWLIST_MISS_BASES.len()
        );
        let zh = render_blocked_bases_section_zh("/Users/test/.kaya", OsFlavor::Macos);
        let en = render_blocked_bases_section_en("/Users/test/.kaya", OsFlavor::Macos);
        // echo 和 printf 必须显式出现 + 解释 subshell 攻击风险
        assert!(
            zh.contains("echo / printf"),
            "zh must list echo / printf in allowlist-miss"
        );
        assert!(
            en.contains("echo / printf"),
            "en must list echo / printf in allowlist-miss"
        );
        // 必须解释 subshell 攻击风险
        assert!(
            zh.contains("subshell") || zh.contains("substitution"),
            "zh must explain echo subshell attack"
        );
        assert!(
            en.contains("subshell") || en.contains("substitution"),
            "en must explain echo subshell attack"
        );
    }

    /// **关键防御**:prompt 不能把任何 ALLOWED_BASES 标为 blocked,否则 LLM
    /// 看见"ls 在拒绝列表"就不敢调用 ls。这是 drift 检测的核心。
    ///
    /// **已知例外**(stage 优先级矛盾):某些 base 在 policy.rs 的 METADATA 里
    /// allow,但 safety.rs 的对应 OPERATION / DANGEROUS regex 后跑拒。**net
    /// 效果是拒**,所以允许在 blocked section 里提到它们。这些 base 实际
    /// 上 LLM 也跑不动(例如 `brew` 在 METADATA,但 `brew install` 拒;
    /// LLM 看到 brew 在 blocked section 反而是正确提示)。
    ///
    /// 长期方案:做一个 `net_blocked_bases()` helper,从 policy.rs + safety.rs
    /// 推出真正的 net-blocked 集合,BLOCKED_BASES const 跟它对齐。当前用
    /// skip list 过渡(明确标注矛盾,跟隐式 drift 区别开)。
    ///
    /// 检查策略:解析 markdown 表格,只检查**第一列**(base 列),reason 列
    /// 自由文本可以提到任何 base(包括用作对比,如"alias 在 METADATA 但
    /// unalias 不在")。
    #[test]
    fn blocked_bases_does_not_list_any_allowed_base() {
        let zh = render_blocked_bases_section_zh("/Users/test/.kaya", OsFlavor::Macos);
        let en = render_blocked_bases_section_en("/Users/test/.kaya", OsFlavor::Macos);

        // Stage 优先级矛盾:policy 允许但 safety 后跑拒的 base
        const STAGE_OVERRIDE_BASES: &[&str] = &[
            "brew",      // CORE_ALLOWED_BASES + OP_BREW_SERVICES/OP_BREW_TAP/DANGEROUS_BREW_INSTALL
            "launchctl", // MACOS_EXTRA_BASES + OP_LAUNCHCTL/DANGEROUS_LAUNCHCTL_LOAD
            "npm",       // CORE_ALLOWED_BASES + OP_NPM_PNPM/DANGEROUS_NPM_INSTALL_G
            "pnpm",      // CORE_ALLOWED_BASES + OP_NPM_PNPM
            "yarn",      // CORE_ALLOWED_BASES + OP_NPM_PNPM
            "bun",       // CORE_ALLOWED_BASES + OP_NPM_PNPM
            "pip",       // CORE_ALLOWED_BASES + OP_PIP_RE
            "pip3",      // CORE_ALLOWED_BASES + OP_PIP_RE
            "git",       // CORE_ALLOWED_BASES + OP_GIT_PUSH_RE
            "docker",    // (实际 policy.rs 没 docker?查) + OP_DOCKER
            "systemctl", // CORE_ALLOWED_BASES + OP_SYSTEMCTL_RE
            "apt",       // CORE_ALLOWED_BASES + OP_APT_YUM_RE
            "yum",       // (yum 不在 CORE 但 apt 模式同理拒)
            "tail",      // STREAM_TRANSFORMERS 但 `tail -f` 触发 REPL_TAIL_F_RE
            "awk",       // STREAM_TRANSFORMERS 但 bare awk / awk in-program write 拒
            "sed",       // STREAM_TRANSFORMERS 但 `sed 'w PATH'` 在 PERMANENT_BLACKLIST
            "less",      // FILE_READERS 但 safety REPL_LESS_MORE_RE 拒 bare / 不带路径
            "more",      // 同上
            "mount",     // CORE_ALLOWED_BASES + DANGEROUS_MOUNT_RE
            "chown",     // 不在 METADATA 但 DANGEROUS_CHOWN_RE 拒
            "gem",       // CORE_ALLOWED_BASES + OP_GEM_RE
            "ssh",       // 不在 METADATA 但 PERMANENT_BLACKLIST / REPL 都拒
            "kill",      // 不在 METADATA 但 safety OP_KILL_RE 拒
        ];

        // 抽出所有 ALLOWED_BASES + STREAM_TRANSFORMERS + FILE_READERS
        let allowed: std::collections::HashSet<&str> = METADATA
            .iter()
            .chain(STREAM_TRANSFORMERS.iter())
            .chain(FILE_READERS.iter())
            .copied()
            .collect();

        // 解析 markdown 表格,只检查**第一列**(`| <backtick content> |`)。
        // 第一列是 base,LLM 会把它当作"被拒的 base"读。reason 列(第二列)
        // 不检查,因为里面有自由文本可以提及 allowed base 做对比说明。
        fn first_column_cells(table: &str) -> Vec<String> {
            table
                .lines()
                .filter(|l| l.starts_with("| ") && !l.starts_with("| ---"))
                .filter_map(|l| {
                    // 拆 `| ` 取第二段(第一列)
                    l.split('|').nth(1).map(|c| c.trim().to_string())
                })
                .filter(|c| !c.is_empty())
                .collect()
        }

        for (label, content) in [("zh", &zh), ("en", &en)] {
            let first_col = first_column_cells(content);
            for base in &allowed {
                if base.len() < 3 {
                    continue;
                }
                if matches!(*base, "tr" | "md5" | "shasum" | "sha256sum" | "wc" | "id") {
                    continue;
                }
                if STAGE_OVERRIDE_BASES.contains(base) {
                    continue;
                }
                // 第一列里**作为 cell 主体**(不含部分匹配)出现
                let cell_match = |cell: &str| -> bool {
                    let trimmed = cell.trim().trim_matches('`');
                    // 整 cell 等于 base,或 cell 是 `<base>/...` / `<base> ...` 形式
                    trimmed == *base
                        || trimmed.starts_with(&format!("{}/", base))
                        || trimmed.starts_with(&format!("{} ", base))
                };
                for cell in &first_col {
                    if cell_match(cell) {
                        panic!(
                            "{} blocked section first column contains ALLOWED base `{}` (cell: `{}`)",
                            label, base, cell
                        );
                    }
                }
            }
        }
    }

    // ─── Windows 移植 Phase 1c:Windows flavor 文案断言 ─────────────────────
    //
    // 本机是 macOS,Windows 用例全部按显式 `OsFlavor::Windows` 渲染
    // (blocked_rows / cheat_sheet_rows / conditional_* 都是 flavor 纯函数),
    // 不依赖 `OsFlavor::current()`。

    /// Windows flavor 的 blocked 表必须出 Windows  deny 示例(winget /
    /// Set-ExecutionPolicy / reg / Get-Clipboard 等,全部核对过确实会被
    /// 对应类别拒),且不再出 macOS 专属示例(brew install / launchctl /
    /// defaults write / pbcopy / screencapture / osascript)。
    #[test]
    fn windows_blocked_tables_contain_windows_examples_zh_en() {
        let zh = render_blocked_bases_section_zh("C:/Users/test/.kaya", OsFlavor::Windows);
        let en = render_blocked_bases_section_en("C:/Users/test/.kaya", OsFlavor::Windows);
        for token in [
            "winget",
            "Set-ExecutionPolicy",
            "reg add",
            "Get-Clipboard",
            "Remove-Item -Recurse -Force",
            "iex",
            "Stop-Process",
            "Set-Content",
            "format C:",
        ] {
            assert!(zh.contains(token), "zh windows blocked missing `{token}`");
            assert!(en.contains(token), "en windows blocked missing `{token}`");
        }
        for token in [
            "brew install",
            "launchctl",
            "defaults write",
            "pbcopy",
            "screencapture",
            "osascript",
            "systemctl",
        ] {
            assert!(
                !zh.contains(token),
                "zh windows blocked must NOT contain macOS-only `{token}`"
            );
            assert!(
                !en.contains(token),
                "en windows blocked must NOT contain macOS-only `{token}`"
            );
        }
        // 表规模 sanity(防未来误删成空表)
        assert!(WINDOWS_DANGEROUS_BASES.len() >= 10);
        assert!(WINDOWS_OPERATION_BASES.len() >= 10);
        assert!(WINDOWS_BLACKLIST_BASES.len() >= 8);
        assert!(WINDOWS_ALLOWLIST_MISS_BASES.len() >= 5);
    }

    /// 条件性 deny 小节:trusted_root 参数化(不再硬编码 `~/.kaya/`),
    /// Windows flavor 的读取器示例含 Get-Content / type,扩展名示例含
    /// .msi / .bat / .cmd,不再出 .dmg / .pkg / .app。
    #[test]
    fn conditional_deny_parameterizes_trusted_root_and_flavor_examples() {
        for os in [OsFlavor::Macos, OsFlavor::Windows] {
            let zh = render_blocked_bases_section_zh("/Users/test/.kaya", os);
            let en = render_blocked_bases_section_en("/Users/test/.kaya", os);
            assert!(
                zh.contains("/Users/test/.kaya"),
                "zh conditional deny must embed trusted_root"
            );
            assert!(
                en.contains("/Users/test/.kaya"),
                "en conditional deny must embed trusted_root"
            );
            assert!(
                !zh.contains("~/.kaya"),
                "zh must NOT hardcode ~/.kaya anymore"
            );
            assert!(
                !en.contains("~/.kaya"),
                "en must NOT hardcode ~/.kaya anymore"
            );
        }
        let zh = render_blocked_bases_section_zh("C:/Users/test/.kaya", OsFlavor::Windows);
        assert!(zh.contains("Get-Content"), "windows readers example");
        assert!(zh.contains(".msi"), "windows blocked ext example");
        assert!(!zh.contains(".dmg"), "macOS-only ext must not show");
    }

    /// Windows flavor 的 blocked 表第一列同样不得误标任何 Windows allowlist
    /// base(与 blocked_bases_does_not_list_any_allowed_base 同一防御,数据
    /// 源换成 allowed_bases_for / stream_transformers_for / file_readers_for
    /// 的 Windows 集;Windows gate 大小写不敏感,cell 转小写再比)。
    #[test]
    fn windows_blocked_bases_do_not_list_allowed_bases() {
        let zh = render_blocked_bases_section_zh("C:/Users/test/.kaya", OsFlavor::Windows);
        let en = render_blocked_bases_section_en("C:/Users/test/.kaya", OsFlavor::Windows);

        // 与 macOS 版同一 skip list:policy 允许但 safety 后跑拒的 base
        // (net 效果是拒,出现在 blocked 表是正确提示)。
        const STAGE_OVERRIDE_BASES: &[&str] = &[
            "brew",
            "launchctl",
            "npm",
            "pnpm",
            "yarn",
            "bun",
            "pip",
            "pip3",
            "git",
            "docker",
            "systemctl",
            "apt",
            "yum",
            "tail",
            "awk",
            "sed",
            "less",
            "more",
            "mount",
            "chown",
            "gem",
            "ssh",
            "kill",
        ];

        let allowed: std::collections::HashSet<String> = allowed_bases_for(OsFlavor::Windows)
            .into_iter()
            .chain(stream_transformers_for(OsFlavor::Windows))
            .chain(file_readers_for(OsFlavor::Windows))
            .map(|s| s.to_string())
            .collect();

        fn first_column_cells(table: &str) -> Vec<String> {
            table
                .lines()
                .filter(|l| l.starts_with("| ") && !l.starts_with("| ---"))
                .filter_map(|l| l.split('|').nth(1).map(|c| c.trim().to_string()))
                .filter(|c| !c.is_empty())
                .collect()
        }

        for (label, content) in [("zh", &zh), ("en", &en)] {
            let first_col = first_column_cells(content);
            for base in &allowed {
                if base.len() < 3 {
                    continue;
                }
                if matches!(
                    base.as_str(),
                    "tr" | "md5" | "shasum" | "sha256sum" | "wc" | "id"
                ) {
                    continue;
                }
                if STAGE_OVERRIDE_BASES.contains(&base.as_str()) {
                    continue;
                }
                for cell in &first_col {
                    let trimmed = cell.trim().trim_matches('`').to_lowercase();
                    if trimmed == *base
                        || trimmed.starts_with(&format!("{}/", base))
                        || trimmed.starts_with(&format!("{} ", base))
                    {
                        panic!(
                            "{label} windows blocked section first column contains ALLOWED base `{base}` (cell: `{cell}`)"
                        );
                    }
                }
            }
        }
    }

    /// Windows flavor 的 cheat-sheet:5 个 prefix 结构不变,条目换成
    /// Windows 高频必避 base;zh / en 内容一致(同一 const 渲染)。
    #[test]
    fn windows_cheat_sheet_renders_windows_bases() {
        let zh = render_cheat_sheet_zh(OsFlavor::Windows);
        let en = render_cheat_sheet_en(OsFlavor::Windows);
        for prefix in [
            "[safety:dangerous]",
            "[safety:repl]",
            "[safety:operation]",
            "[policy:blacklist]",
            "[policy:allowlist-miss]",
        ] {
            assert!(
                zh.contains(prefix),
                "zh windows cheat-sheet missing {prefix}"
            );
            assert!(
                en.contains(prefix),
                "en windows cheat-sheet missing {prefix}"
            );
        }
        for token in [
            "winget",
            "Set-ExecutionPolicy",
            "Get-Clipboard",
            "Stop-Process",
        ] {
            assert!(
                zh.contains(token),
                "zh windows cheat-sheet missing `{token}`"
            );
            assert!(
                en.contains(token),
                "en windows cheat-sheet missing `{token}`"
            );
        }
        for token in ["brew", "pbcopy", "screencapture", "defaults write"] {
            assert!(
                !zh.contains(token),
                "zh windows cheat-sheet must NOT contain `{token}`"
            );
            assert!(
                !en.contains(token),
                "en windows cheat-sheet must NOT contain `{token}`"
            );
        }
    }

    /// `_for(os)` 清单变体:Windows 集含 Windows 专属 base、不含 macOS 专属
    /// base;`type` 例外(Windows 从 METADATA 剔除、改收 FILE_READERS)。
    #[test]
    fn render_lists_for_windows_flavor() {
        let meta = render_metadata_list_for(OsFlavor::Windows);
        assert!(meta.contains("get-process"));
        assert!(meta.contains("where"));
        assert!(meta.contains("get-command"));
        assert!(!meta.contains("sw_vers"));
        assert!(!meta.contains("launchctl"));
        // `type` 例外:Windows 上是 Get-Content alias(读内容),不在 METADATA
        assert!(!meta.split(" / ").any(|b| b == "type"));
        let files = render_file_readers_list_for(OsFlavor::Windows);
        assert!(files.contains("get-content"));
        assert!(files.contains("type"));
        let stream = render_stream_transformers_list_for(OsFlavor::Windows);
        assert!(stream.contains("select-string"));
        // macOS 集不受 Windows 表污染
        let meta_mac = render_metadata_list_for(OsFlavor::Macos);
        assert!(!meta_mac.contains("get-process"));
        assert!(meta_mac.contains("sw_vers"));
    }

    /// deny 类别渲染:trusted_root 参数化后,`~/.kaya/` 字面量不再出现。
    #[test]
    fn deny_categories_markdown_substitutes_trusted_root() {
        let md = render_deny_categories_markdown("C:/Users/test/.kaya", Locale::ZhCn);
        assert!(md.contains("C:/Users/test/.kaya/"));
        assert!(!md.contains("~/.kaya"));
    }

    /// en 渲染(2026-10-06 本地化 Phase R4):前缀集合不变,描述为英文;
    /// trusted_root 替换两语言同口径。
    #[test]
    fn deny_categories_markdown_en_renders_english_descriptions() {
        let md = render_deny_categories_markdown("/Users/test/.kaya", Locale::En);
        for prefix in [
            "[safety:dangerous]",
            "[safety:repl]",
            "[safety:operation]",
            "[policy:blacklist]",
            "[policy:allowlist-miss]",
            "[policy:trusted-read-miss]",
            "[policy:trusted-download-miss]",
        ] {
            assert!(md.contains(prefix), "en deny markdown missing: {prefix}");
        }
        assert!(md.contains("Destructive operations"));
        assert!(md.contains("/Users/test/.kaya/"));
        // zh 锚点描述不应出现在 en 渲染里。
        assert!(!md.contains("破坏性操作"));
        assert!(!md.contains("白名单"));
    }

    /// 锁住:render_allowed_section_zh/en **完整**包含 blocked section
    #[test]
    fn render_allowed_section_embeds_blocked_bases_section() {
        let zh = render_allowed_section_zh("/Users/test/.kaya", OsFlavor::Macos);
        let en = render_allowed_section_en("/Users/test/.kaya", OsFlavor::Macos);
        // 关键标记:每张子表的 heading
        assert!(zh.contains("## 主动避开"), "zh missing 主动避开 section");
        assert!(
            zh.contains("### `[safety:dangerous]`"),
            "zh missing dangerous subheading"
        );
        assert!(
            zh.contains("### `[safety:repl]`"),
            "zh missing repl subheading"
        );
        assert!(
            zh.contains("### `[safety:operation]`"),
            "zh missing operation subheading"
        );
        assert!(
            zh.contains("### `[policy:blacklist]`"),
            "zh missing blacklist subheading"
        );
        assert!(
            zh.contains("### `[policy:allowlist-miss]`"),
            "zh missing allowlist-miss subheading"
        );
        assert!(
            zh.contains("### 条件性 deny"),
            "zh missing conditional deny section"
        );
        assert!(
            en.contains("## Avoid these"),
            "en missing Avoid these section"
        );
        assert!(
            en.contains("### `[safety:dangerous]`"),
            "en missing dangerous subheading"
        );
        assert!(
            en.contains("### `[safety:repl]`"),
            "en missing repl subheading"
        );
        assert!(
            en.contains("### `[safety:operation]`"),
            "en missing operation subheading"
        );
        assert!(
            en.contains("### `[policy:blacklist]`"),
            "en missing blacklist subheading"
        );
        assert!(
            en.contains("### `[policy:allowlist-miss]`"),
            "en missing allowlist-miss subheading"
        );
        assert!(
            en.contains("### Conditional deny"),
            "en missing conditional deny section"
        );
    }

    /// **核心对齐测试**:zh 和 en 必须包含同样的 high-traffic base 集合。
    /// 这是 gate ↔ prompt 对齐的最后一道锁 —— 任何语言版本的 prompt 不能
    /// 漏说某个 base。
    #[test]
    fn zh_and_en_blocked_bases_consistent() {
        let zh = render_blocked_bases_section_zh("/Users/test/.kaya", OsFlavor::Macos);
        let en = render_blocked_bases_section_en("/Users/test/.kaya", OsFlavor::Macos);

        // 关键 base(token)在两边都必须出现。这些是用户实际触发过的:
        // - 用户截图:echo (allowlist-miss)
        // - 用户截图:du (METADATA,但 du 本身不在 blocked 里 —— 验证 allowlist 不冲突)
        // - 安全常识:rm, sudo, vim, ssh, brew install, npm install, eval
        let critical = [
            "rm",
            "sudo",
            "vim",
            "ssh",
            "brew install",
            "npm",
            "eval",
            "echo / printf",
            "env / printenv / set / export",
            "history",
        ];
        for token in critical {
            assert!(
                zh.contains(token),
                "zh blocked section missing critical `{}`",
                token
            );
            assert!(
                en.contains(token),
                "en blocked section missing critical `{}`",
                token
            );
        }

        // 双向长度 sanity(不强制 equal,但要都在 1500+ 字符才有内容)
        assert!(
            zh.len() >= 1500,
            "zh blocked section too short: {}",
            zh.len()
        );
        assert!(
            en.len() >= 1500,
            "en blocked section too short: {}",
            en.len()
        );
    }

    // ─── Round-118 review F5: cheat-sheet zh/en 一致性 ───────────────────────
    //
    // 之前 cheat-sheet 是 system_prompt.rs / system_prompt_en.rs 硬编码手抄,
    // review 发现 drift (ZH 缺 more / osascript / printenv, EN 是 superset)。
    // 现在数据源在 CHEAT_SHEET_BASES,zh/en 都从同一 const 渲染,
    // drift 不可能。这两个测试锁住:
    // 1. zh / en cheat-sheet 都包含 5 个 prefix(结构对齐)
    // 2. zh / en cheat-sheet 包含同样的 high-frequency base token(内容对齐)

    #[test]
    fn cheat_sheet_has_5_categories_in_order() {
        assert_eq!(
            CHEAT_SHEET_BASES.len(),
            5,
            "cheat-sheet must have 5 deny categories in fixed order"
        );
        let expected_prefixes = [
            "[safety:dangerous]",
            "[safety:repl]",
            "[safety:operation]",
            "[policy:blacklist]",
            "[policy:allowlist-miss]",
        ];
        for (i, expected) in expected_prefixes.iter().enumerate() {
            assert_eq!(
                CHEAT_SHEET_BASES[i].0, *expected,
                "cheat-sheet row {} prefix mismatch",
                i
            );
        }
    }

    #[test]
    fn cheat_sheet_zh_en_token_consistency() {
        let zh = render_cheat_sheet_zh(OsFlavor::Macos);
        let en = render_cheat_sheet_en(OsFlavor::Macos);
        // 关键 base token 在两边必须同时出现。覆盖 round-118 review 漏掉的:
        // - more (repl)
        // - osascript (operation)
        // - printenv (blacklist)
        // - dd if= / set builtin / declare 等细节
        let critical_tokens = [
            "rm",
            "sudo",
            "chmod 777",
            "dd",
            "mkfs",
            "mount",
            "brew install",
            "npm install -g",
            "launchctl",
            "vim",
            "less",
            "more",
            "ssh",
            "man",
            "tail -f",
            "python bare",
            "node bare",
            "claude bare",
            "pip install",
            "git push",
            "docker",
            "systemctl",
            "brew services",
            "kill",
            "defaults write",
            "osascript",
            "bash -c",
            "eval",
            "xargs",
            "env",
            "printenv",
            "curl",
            "nc",
            "pbcopy",
            "screencapture",
            "history",
            "echo",
            "printf",
            "unset",
            "set",
            "declare",
        ];
        let mut missing_zh = Vec::new();
        let mut missing_en = Vec::new();
        for token in critical_tokens {
            // token 可能是 `rm` 这种子串,grep 在 zh / en 中是否包含。允许部分匹配
            // (例如 "set" 也会匹配 "set builtin" / "settings" 等,但因为 cheat-sheet
            // 短文本,出现就是有意的)。
            if !zh.contains(token) {
                missing_zh.push(token);
            }
            if !en.contains(token) {
                missing_en.push(token);
            }
        }
        assert!(
            missing_zh.is_empty(),
            "zh cheat-sheet missing critical tokens: {:?}",
            missing_zh
        );
        assert!(
            missing_en.is_empty(),
            "en cheat-sheet missing critical tokens: {:?}",
            missing_en
        );
    }

    /// 关键回归:直接断言 render_cheat_sheet_zh/en 的输出包含所有 5 个 prefix。
    /// 防止未来 contributor 把 cheat-sheet 删了或漏写一个 category。
    #[test]
    fn render_cheat_sheet_outputs_contain_all_5_prefixes() {
        let zh = render_cheat_sheet_zh(OsFlavor::Macos);
        let en = render_cheat_sheet_en(OsFlavor::Macos);
        for prefix in [
            "[safety:dangerous]",
            "[safety:repl]",
            "[safety:operation]",
            "[policy:blacklist]",
            "[policy:allowlist-miss]",
        ] {
            assert!(
                zh.contains(prefix),
                "render_cheat_sheet_zh missing {}",
                prefix
            );
            assert!(
                en.contains(prefix),
                "render_cheat_sheet_en missing {}",
                prefix
            );
        }
    }

    // ─── Live renderer (Round-118) ───────────────────────────────────────
    //
    // tests/live/verify_echo_avoidance.py (and future live verifiers) needs
    // to send the EXACT system prompt the Rust backend sends to the LLM,
    // not a hand-copied approximation. This `#[ignore]` test renders the
    // production system_prompt.rs + system_prompt_en.rs to stdout, framed
    // by sentinel markers the Python script parses out.
    //
    // `#[ignore]` so it doesn't run in normal `cargo test` (which would
    // add ~5s of cargo invocation overhead per test pass). Live verifier
    // runs it via `cargo test ... -- --ignored --nocapture`.
    //
    // Trusted root is read from $LIVE_TRUSTED_ROOT (default `/Users/test/.kaya`).
    // Tools list matches the production desktop default (probe_env +
    // list_dir + run_shell) — Tavily tools are off by default and
    // verified separately via search-providers.spec.ts.
    #[test]
    #[ignore]
    fn live_render_system_prompt_zh_and_en() {
        let trusted_root =
            std::env::var("LIVE_TRUSTED_ROOT").unwrap_or_else(|_| "/Users/test/.kaya".to_string());
        let tools: &[&str] = &["probe_env", "list_dir", "run_shell"];
        let prompt_zh = crate::llm::system_prompt::system_prompt(&trusted_root, tools);
        let prompt_en = crate::llm::system_prompt_en::system_prompt_en(&trusted_root, tools);
        println!("===ZH_SYSTEM_PROMPT_START===");
        println!("{}", prompt_zh);
        println!("===ZH_SYSTEM_PROMPT_END===");
        println!("===EN_SYSTEM_PROMPT_START===");
        println!("{}", prompt_en);
        println!("===EN_SYSTEM_PROMPT_END===");
    }
}
