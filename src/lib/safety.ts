// 危险命令检测:拦截需要二次确认的高危操作
//
// # 扫描策略(由浅到深,3 层递归)
//
//   1. 直接对 command 字面跑 DANGEROUS_PATTERNS
//   2. 抽出 heredoc body、$(...) / `...` 内容、eval / bash -c 参数
//   3. 对每段抽出来的子串递归喂给 checkCommandSafety
//
// 之前只扫字面,意味着 `eval "sudo ls"` / `bash -c "sudo ls"` /
// `cat <<EOF\nsudo rm -rf /\nEOF` 都能绕过。这一版把常见 shell 逃逸路径都补上。
//
// # 深度限制
//
//   3 层。`$(echo $(echo $(...)))` 这种病理输入 4 层就爆栈或者误报,
//   而且合法用户代码几乎不会嵌套到那种深度。3 层覆盖 99% 真实逃逸。
//
// # 不做什么
//
//   - 不做 AST parse(shell 完整 AST 需要 bash 自己的 parser 库,得不偿失)
//   - 不解 base64(用户可以把命令 base64 编码绕过 —— 但那已经算"主动逃逸",
//     不是误触,safety 拦不住也不应该拦)

import { checkPathEscapes, expandHome, extractShellSubstrings } from "./cwdGuard";
import { useStore } from "./store";
// Round-67 (T10) TS mirror of Rust safety.rs change: each emitted reason
// is wrapped via `formatDenyReason(DenySubcategory::*, human)` so it
// carries a `[safety:dangerous]` / `[safety:repl]` / `[safety:operation]`
// prefix that the LLM system prompt + audit judge can grep on. Mirrors
// `crates/kaya-core/src/llm/safety.rs::check_inner` (Round-67 T5) which
// reuses the `DenySubcategory` enum from `policy.rs`.
//
// 2026-10-06 本地化 Phase R4:人话标签改 (zh, en) 双份(与 Rust 的
// `SafetyLabel` 同构),按 locale 选取;zh 逐字节冻结,缺省 locale 为
// zh 时既有子串断言(如 `s.includes("递归删除")`)不受影响。
import { DEFAULT_LOCALE, type Locale } from "./locale";
import { formatDenyReason, type DenySubcategory } from "./runShellPolicy";

/** deny 人话标签 (zh, en) 对 —— mirror of Rust `safety.rs::SafetyLabel`。 */
interface SafetyLabel {
  zh: string;
  en: string;
}

/**
 * Wrap a safety-table human reason with the corresponding
 * `[safety:<sub>]` prefix and push onto the reasons list — skipping
 * duplicates (mirrors Rust's `if !reasons.contains(&prefixed)` guard
 * in `check_inner`).
 *
 * Round-67 (T10) TS mirror. Sub is fixed to the 3 safety-relevant
 * variants of `DenySubcategory` (`Dangerous` / `Repl` / `Operation`)
 * to keep the dispatch table typesafe — the other 4 policy-only
 * variants (`Blacklist` / `AllowlistMiss` / `TrustedReadMiss` /
 * `TrustedDownloadMiss`) are never produced here, the safety gate
 * doesn't use them.
 *
 * Phase R4:label 按 locale 取 zh/en(mirrors Rust `check_inner` 的
 * `pick` 闭包)。
 */
function pushSafetyReason(
  reasons: string[],
  sub: "Dangerous" | "Repl" | "Operation",
  label: SafetyLabel,
  locale: Locale,
): void {
  const human = locale === "en" ? label.en : label.zh;
  const prefixed = formatDenyReason(sub as DenySubcategory, human);
  if (!reasons.includes(prefixed)) reasons.push(prefixed);
}

const DANGEROUS_PATTERNS: Array<{ pattern: RegExp; reason: SafetyLabel }> = [
  // Mirror of Rust DANGEROUS_RM_RF_RE — `rm` with the recursive flag at a
  // flag-meaningful position (start of short-flag bundle, or `recursive`
  // long flag). Catches `rm -rf /`, `rm -rf $HOME`, `rm -r /`, `rm -fr /`,
  // `rm --recursive /`, `rm -rfv /tmp/x`.
  //
  // Does NOT match `rm /tmp/foo` (no flag), `rm -v /tmp/foo`
  // (verbose single-file), `rm -i /tmp/foo` (interactive single-file),
  // `rm --force /tmp/foo` (force, no recursive), `rm --preserve-root`
  // (`preserve` doesn't start with the recursive-letter set), `rm
  // --no-preserve-root`, `rm --interactive`, `rm --verbose`.
  //
  // Round-5 (2026-06-23): the previous `\brm\s+(?:-{1,2}[\w-]*[rR][\w-]*
  // \s+)+` matched ANY flag containing the letter `r` — `--force`,
  // `--preserve-root`, `--no-preserve-root`, `--interactive`, `--verbose`
  // were all silently flagged as recursive deletes. The new regex requires
  // `r`/`R` at a flag-MEANINGFUL position: either the start of a
  // short-flag bundle, or the long flag `recursive`. Must stay in sync
  // with Rust `crates/kaya-core/src/llm/safety.rs::DANGEROUS_RM_RF_RE`.
  {
    pattern:
      /\brm\s+(?:-{1,2}[\w-]*\s+)*(?:-{1,2}(?:[rR][\w-]*|[fFiIvV]*[rR][fFiIvV]*)[\w-]*\s+|--recursive[\w-]*\s+)(?:-{1,2}[\w-]*\s+)*\S+/,
    reason: { zh: "递归删除文件", en: "recursive file deletion" },
  },
  { pattern: /\bsudo\b/, reason: { zh: "提权操作", en: "privilege escalation" } },
  // doas is OpenBSD/macOS privilege-escalation equivalent of sudo.
  // Mirror of the Rust `dangerous_re` doas pattern (see
  // crates/kaya-core/src/llm/safety.rs::DANGEROUS_PATTERNS).
  { pattern: /\bdoas\b/, reason: { zh: "提权操作", en: "privilege escalation" } },
  {
    pattern: /\bchmod\s+(-[a-zA-Z]+\s+)*(777|666|0777|0666|a\+rwx)\b/,
    reason: { zh: "放宽权限到最大", en: "loosening permissions to maximum" },
  },
  { pattern: /\bchown\b/, reason: { zh: "修改文件所有权", en: "changing file ownership" } },
  { pattern: /\bmount\b/, reason: { zh: "挂载文件系统", en: "mounting filesystem" } },
  { pattern: /\bdd\s+(if|of)=/, reason: { zh: "块设备写入", en: "block device write" } },
  { pattern: /\bmkfs\b/, reason: { zh: "格式化文件系统", en: "formatting filesystem" } },
  { pattern: />\s*\/dev\/(sd|nvme|hda)/, reason: { zh: "直写磁盘设备", en: "direct disk device write" } },
  // Curl / wget safety patterns must mirror Rust `safety.rs` EXACTLY.
// Round-17 (2026-06-17) history: bare `\bcurl\b` / `\bwget\b` patterns were
// removed from this table because they caused drift on commands like
// `which curl` (Rust allowed → TS replay denied → `decision-mismatch`
// reported on every session). The policy gate (`src/lib/runShellPolicy.ts`
// CONTENT_READER_PATTERNS) keeps the bare patterns because `policy` is the
// FIRST gate and it catches curl/wget regardless of argv form.
// Curl / wget safety patterns must mirror Rust `safety.rs` EXACTLY.
  // Round-57 (2026-06-28): the URL-form patterns
  // (`curl\s+https?://`, `wget\s+https?://`) were REMOVED from this
  // table. The policy gate now handles ALL curl / wget decisions
  // (trusted_download sub-stage allows `curl -o <in root> URL`; the
  // existing `\bcurl\b` / `\bwget\b` blacklist denies everything
  // else), so the safety gate's "网络下载工具" reason was redundant
  // and would over-deny the new trusted_download path. The
  // pipe-to-shell patterns (next two entries) stay — `curl URL | sh`
  // is still a remote-code-execution vector regardless of trusted
  // download. Must stay in sync with
  // `crates/kaya-core/src/llm/safety.rs`.
  // Mirror of Rust DANGEROUS_CURL_PIPE_SH_RE / DANGEROUS_WGET_PIPE_SH_RE.
  // Round-5 (2026-06-23): the alternation now includes `da` so
  // `curl ... | dash` is caught (the previous regex required at least one
  // of `bash`/`zsh`/`fish`/`ksh` prefix letters and silently let `dash`
  // through). `[^|]*` (non-greedy pipe-content) replaces the old `.*` so
  // `curl ... | jq` / `curl ... | grep` (non-shell pipes) are NOT caught.
  // Must stay in sync with
  // `crates/kaya-core/src/llm/safety.rs::DANGEROUS_CURL_PIPE_SH_RE`.
  {
    pattern: /\bcurl\b[^|]*\|\s*(sudo\s+)?(?:ba|da|z|fi|k)?sh\b/,
    reason: { zh: "远程脚本直跑", en: "piping remote script to shell" },
  },
  {
    pattern: /\bwget\b[^|]*\|\s*(sudo\s+)?(?:ba|da|z|fi|k)?sh\b/,
    reason: { zh: "远程脚本直跑", en: "piping remote script to shell" },
  },
  { pattern: /\bnpm\s+install\s+-g\b/, reason: { zh: "全局安装 npm 包", en: "global npm install" } },
  {
    pattern: /\bpip\s+install\b.*--break-system-packages/,
    reason: { zh: "破坏系统 Python", en: "breaking system Python" },
  },
  { pattern: /\bbrew\s+install\b/, reason: { zh: "Homebrew 安装", en: "Homebrew install" } },
  { pattern: /\bbrew\s+uninstall\b/, reason: { zh: "Homebrew 卸载", en: "Homebrew uninstall" } },
  {
    pattern: /\bdiskutil\s+(eraseDisk|partitionDisk|apfs|eraseVolume)/,
    reason: { zh: "磁盘分区操作", en: "disk partitioning" },
  },
  { pattern: /\blaunchctl\s+(un)?load\b/, reason: { zh: "修改系统服务", en: "modifying system services" } },
  // Round-67-followup: awk in-program write — `awk '{print > "PATH"}' file`
  // writes awk output to PATH. Defense-in-depth — currently masked by
  // REPL `\b(awk|gawk|mawk|nawk)\b` (which catches ALL awk-family
  // invocations), but if a future round widens awk into a first-position
  // reader, the in-program `>` / `>>` redirect would silently slip
  // through the policy gate. Round-67-followup C1: covered variants
  // `gawk` / `mawk` / `nawk` in addition to `awk` — same `> PATH` /
  // `>> PATH` in-program syntax across all four. Mirror of Rust
  // `DANGEROUS_AWK_IN_PROGRAM_WRITE_RE` in safety.rs.
  {
    pattern: /\b(awk|gawk|mawk|nawk)\b[^|;&]*>\s*["']?[~/`$/\w]/,
    reason: { zh: "脚本内重定向写文件", en: "in-script redirect writes file" },
  },
  // v2.1.10 review R2 修复(H-R2-1):sed script 的 `w` / `r` / `R` /
  // `e` 命令兜底 —— `w` 把匹配行写到任意路径、`r`/`R` 把任意文件读进
  // 输出流、GNU `e` 执行 shell 命令。policy 层在 Layer 1/3/5/7 已有
  // 同款拦截;这里是 safety 层的纵深防御(awk 有同款先例)—— safety
  // 的字面扫描覆盖整条命令串与 heredoc / $(...) 抽出的子串。正则与
  // policy 层三条同源(`sed 's/a/e x/'` 这类替换文本 FP 刻意接受,
  // fail-closed)。Mirror of Rust `DANGEROUS_SED_SCRIPT_WRITE_READ_RE`。
  {
    pattern: /\bsed\b[^|;&]*['"`][^'"`]*(?:\b|[0-9$])(?:[wrR]\s*\S|e(?:\s*\S|[;}'"`]))/,
    reason: {
      zh: "sed 脚本写/读文件或执行命令",
      en: "sed script writes/reads files or executes commands",
    },
  },
  // 2026-10-04 review 修复(M5):where-object scriptblock 内的文件读 /
  // 代码执行 / 网络字面量(普通过滤用法保留)。窗口从 `{` 扫到下一个
  // `|` 或串尾,刻意跨 `}`(独立评审 I1:`[^}]*` 会被嵌套 `@{}` 零成本
  // 绕过);停在 `|` 保住下游合法管道段(`… | where {…} | Get-Content`
  // 不命中)。已知残余:块内内层管道会截断窗口(浅层扫描定位是抬高
  // 注入成本)。Mirror of Rust `DANGEROUS_WHERE_OBJECT_RE`。
  {
    pattern:
      /(?:where-object|\bwhere|\?)\s*\{[^|]*(?:readalltext|readalllines|get-content|\[system\.io|\[io\.file|invoke-expression|\biex\b|invoke-command|invoke-webrequest|invoke-restmethod|\biwr\b|\birm\b|\bcurl\b|\bwget\b|start-process|net\.webclient|downloadstring)/i,
    reason: {
      zh: "PowerShell 过滤器内危险调用 (where-object)",
      en: "dangerous call inside PowerShell filter (where-object)",
    },
  },
  // ─── Windows 危险面(Windows 移植 Phase 1b,两平台并集)─────────────
  //
  // 并集推理同 policy.rs 黑名单:pwsh 自带 Unix alias,Unix 危险面在
  // Windows 活着;Windows cmdlet 在 Unix 不存在,匹配到也无害(顶多
  // 误拒,fail-closed 可接受)。Mirror of Rust safety.rs 的
  // DANGEROUS_WIN_* / DANGEROUS_DISKPART / ... 表(顺序一致,多命中时
  // reason 拼接顺序对齐)。
  {
    // `format C:` — 格式化磁盘。**刻意不用** bare `\bformat\b`:
    // 会误杀 `git format-patch` 等含 format 子串的合法命令;真实形态
    // 必带盘符参数,锚定盘符更准。Mirror of DANGEROUS_WIN_FORMAT_RE。
    pattern: /\bformat\s+(?:\/\S+\s+)*[a-zA-Z]:/i,
    reason: { zh: "格式化磁盘 (format)", en: "disk format (format)" },
  },
  { pattern: /\bdiskpart\b/i, reason: { zh: "磁盘分区操作 (diskpart)", en: "disk partitioning (diskpart)" } },
  {
    pattern: /\bbcdedit\b/i,
    reason: { zh: "修改启动配置 (bcdedit)", en: "boot configuration change (bcdedit)" },
  },
  {
    pattern: /\breg(\.exe)?\s+(delete|add)\b/i,
    reason: { zh: "写注册表 (reg add/delete)", en: "registry write (reg add/delete)" },
  },
  {
    pattern: /\bset-executionpolicy\b/i,
    reason: { zh: "改 PowerShell 执行策略", en: "changing PowerShell execution policy" },
  },
  {
    pattern: /\b(stop|restart)-computer\b/i,
    reason: {
      zh: "系统关机/重启 (Stop/Restart-Computer)",
      en: "system shutdown/restart (Stop/Restart-Computer)",
    },
  },
  { pattern: /\bclear-disk\b/i, reason: { zh: "清空磁盘 (Clear-Disk)", en: "disk wipe (Clear-Disk)" } },
  {
    // `Remove-Item -Recurse -Force` ≈ `rm -rf`。两个旗标需同时出现,
    // 顺序任意(JS 同样无 lookaround,照抄 Rust 的两路 alternation)。
    // PowerShell 旗标可前缀缩写(`-r` / `-f`),覆盖 `-r|recurse` /
    // `-f|force` 两档;更短的中间缩写(-rec / -fo)不覆盖,由 policy
    // allowlist-miss 兜底。Mirror of DANGEROUS_REMOVE_ITEM_RF_RE。
    pattern:
      /\bremove-item\b(?:[^|;&]*-(r|recurse)\b[^|;&]*-(f|force)\b|[^|;&]*-(f|force)\b[^|;&]*-(r|recurse)\b)/i,
    reason: {
      zh: "递归删除文件 (Remove-Item -Recurse -Force)",
      en: "recursive file deletion (Remove-Item -Recurse -Force)",
    },
  },
];

/// LLM 专属:REPL / 交互式程序 / 脚本解释器。命中拦下,即使 LLM 误以为是查询工具。
///
/// **重要**:这是 Rust `safety.rs::REPL_PATTERNS` 的 deterministic-replay 镜像。
/// 改这里必须同步改 Rust 端,否则 audit judge 的 deterministic-replay 会把
/// 一边允许 / 一边拒绝的 event 报成 decision-mismatch drift。
/// 同步 contract 验证靠 cargo test `repl_patterns_cover_*` + TS test
/// `safety.test.ts`。
const REPL_PATTERNS: Array<{ pattern: RegExp; reason: SafetyLabel }> = [
  // REPL-only:命中即拦。Round-132 (v1.1.11, user-reported 2026-07-22):
  // `\bssh\b` (and the other `\b<tool>\b` patterns below) used to
  // trip on file paths / URL segments containing the tool name —
  // e.g. `curl -o ~/.kaya/mcp-ssh-manager-readme.md URL` was
  // falsely flagged as invoking the SSH REPL because `\b` matches
  // the alpha↔non-word transition between `-`/`/` and the next
  // letter. Tightened every pattern to require the tool to be
  // preceded by start-of-string OR a shell separator / whitespace
  // / parenthesis — i.e. appear as the actual command (or a
  // pipe-segment command), not as a path-segment token.
  // claude 例外:用 (?:^|(?<=[;&|])) 锚定,确保 claude 是命令本身而非参数(如 which claude);
  // 放行 --version/-V/--help 等一次性查询(立即退出,不进 REPL)
  {
    pattern: /(?:^|(?<=[;&|]))\s*claude\s*$/,
    reason: { zh: "REPL / 交互式程序", en: "REPL / interactive program" },
  },
  {
    pattern: /(?:^|(?<=[;&|]))\s*claude\s+(?!(-[a-zA-Z]|--)\b)\S/,
    reason: { zh: "REPL / 交互式程序", en: "REPL / interactive program" },
  },
  {
    pattern: /(?:^|[\s;|&<>()])(\b(vim|vi|nvim)\b)/,
    reason: { zh: "REPL / 交互式程序", en: "REPL / interactive program" },
  },
  // 2026-10-04(P2-③):view 家族(view / rvim / gvim / rview / gview /
  // rgview / evim,= vim -R 等 vim 变体)同为交互式编辑器,run_shell
  // 无 TTY 会挂起烧满工具预算。形状比 vim 家族多一段 (\s|$):「view」
  // 是高频文件名用词,\bview\b 会误伤 `cat view.txt`;收紧后
  // `view file` / 裸 `view` 仍拒,`cat view.txt` / `ls views/` 放行。
  // 与 Rust safety.rs REPL_VIEW_RE 逐字符同步。
  {
    pattern: /(?:^|[\s;|&<>()])(view|rvim|gvim|rview|gview|rgview|evim)(\s|$)/,
    reason: { zh: "REPL / 交互式程序", en: "REPL / interactive program" },
  },
  {
    pattern: /(?:^|[\s;|&<>()])(\b(emacs|nano|pico|joe|mg)\b)/,
    reason: { zh: "REPL / 交互式程序", en: "REPL / interactive program" },
  },
  {
    pattern: /(?:^|[\s;|&<>()])(\b(less|more|most)\b)/,
    reason: { zh: "REPL / pager", en: "REPL / pager" },
  },
  {
    pattern: /(?:^|[\s;|&<>()])(\b(htop|top|btop|atop)\b)/,
    reason: { zh: "REPL / 交互式程序", en: "REPL / interactive program" },
  },
  {
    pattern: /(?:^|[\s;|&<>()])ssh\b/,
    reason: { zh: "REPL / 交互式程序", en: "REPL / interactive program" },
  },
  { pattern: /(?:^|[\s;|&<>()])man\b/, reason: { zh: "REPL / pager", en: "REPL / pager" } },
  {
    pattern: /(?:^|[\s;|&<>()])watch\b/,
    reason: { zh: "REPL / 持续运行", en: "REPL / long-running" },
  },
  {
    pattern: /(?:^|[\s;|&<>()])tail\s+-f\b/,
    reason: { zh: "REPL / 持续运行", en: "REPL / long-running" },
  },
  // 脚本解释器:awk 是 Turing-complete 脚本,LLM 可以拿它当 mini-shell 用
  // 读文件 / system() / print 都能写,实质等同 eval。Rust safety.rs 已经拦,
  // TS 镜像之前漏了 → audit judge 报 decision-mismatch drift。
  // Round-67-followup C1: covers all awk-family variants — gawk (GNU,
  // default on stock macOS via /usr/bin/awk symlink), mawk (Debian
  // default), nawk (BSD legacy). All four accept the same in-program
  // `>` / `>>` write syntax, so all four get the same REPL deny.
  {
    pattern: /(?:^|[\s;|&<>()])(\b(awk|gawk|mawk|nawk)\b)/,
    reason: { zh: "REPL / 脚本解释器", en: "REPL / script interpreter" },
  },
  // Bare interpreter:仅在进 REPL 模式时拦(`python` 拦,`python script.py` 不拦)
  // 保持 ^\s*...\s*$ 锚定 —— 这些只在命令是裸解释器时才拦
  {
    pattern: /^\s*python\s*$/,
    reason: { zh: "REPL / 进 python 解释器", en: "REPL / enters python interpreter" },
  },
  {
    pattern: /^\s*python3\s*$/,
    reason: { zh: "REPL / 进 python3 解释器", en: "REPL / enters python3 interpreter" },
  },
  {
    pattern: /^\s*node\s*$/,
    reason: { zh: "REPL / 进 node 解释器", en: "REPL / enters node interpreter" },
  },
  {
    pattern: /^\s*irb\s*$/,
    reason: { zh: "REPL / 进 ruby 解释器", en: "REPL / enters ruby interpreter" },
  },
  {
    pattern: /^\s*iex\s*$/,
    reason: { zh: "REPL / 进 elixir 解释器", en: "REPL / enters elixir interpreter" },
  },
  {
    pattern: /^\s*lua\s*$/,
    reason: { zh: "REPL / 进 lua 解释器", en: "REPL / enters lua interpreter" },
  },
  {
    pattern: /^\s*mysql\s*$/,
    reason: { zh: "REPL / 进 mysql 客户端", en: "REPL / enters mysql client" },
  },
  {
    pattern: /^\s*psql\s*$/,
    reason: { zh: "REPL / 进 psql 客户端", en: "REPL / enters psql client" },
  },
  {
    pattern: /^\s*redis-cli\s*$/,
    reason: { zh: "REPL / 进 redis-cli 客户端", en: "REPL / enters redis-cli client" },
  },
  {
    pattern: /^\s*sqlite3\s*$/,
    reason: { zh: "REPL / 进 sqlite3 客户端", en: "REPL / enters sqlite3 client" },
  },
  {
    pattern: /^\s*bash\s*$/,
    reason: { zh: "REPL / 进 bash 子 shell", en: "REPL / enters bash subshell" },
  },
  {
    pattern: /^\s*zsh\s*$/,
    reason: { zh: "REPL / 进 zsh 子 shell", en: "REPL / enters zsh subshell" },
  },
];

/// LLM 专属:启动 / 操作类(状态变更)。safety 兜 LLM 漏判。
const OPERATION_PATTERNS: Array<{ pattern: RegExp; reason: SafetyLabel }> = [
  // 服务 / 进程控制
  {
    pattern: /\bsystemctl\s+(start|stop|restart|enable|disable|reload)\b/,
    reason: { zh: "服务启停", en: "service start/stop" },
  },
  {
    pattern: /\bbrew\s+services\s+(start|stop|restart)\b/,
    reason: { zh: "服务启停", en: "service start/stop" },
  },
  { pattern: /\bbrew\s+tap\b/, reason: { zh: "添加 brew tap", en: "adding brew tap" } },
  {
    pattern: /\blaunchctl\s+(load|unload|start|stop|bootstrap|bootout)\b/,
    reason: { zh: "launchd 服务控制", en: "launchd service control" },
  },
  { pattern: /\b(kill|pkill|killall)\b/, reason: { zh: "杀进程", en: "killing processes" } },
  { pattern: /\b(shutdown|reboot|halt|poweroff)\b/, reason: { zh: "系统关机", en: "system shutdown" } },
  // 容器 / 编排 / IaC
  {
    pattern: /\bkubectl\s+(apply|create|delete|exec|run|scale)\b/,
    reason: { zh: "K8s 变更", en: "Kubernetes changes" },
  },
  {
    pattern: /\bdocker\s+(run|start|stop|rm|rmi|push|pull|exec)\b/,
    reason: { zh: "Docker 变更", en: "Docker changes" },
  },
  {
    pattern: /\bterraform\s+(apply|destroy|import)\b/,
    reason: { zh: "Terraform 变更", en: "Terraform changes" },
  },
  // 包管理(部分已在 DANGEROUS_PATTERNS,这里补全)
  {
    pattern: /\b(npm|pnpm|yarn|bun)\s+(install|add|remove|uninstall|publish|update|upgrade)\b/,
    reason: { zh: "装包", en: "package installation" },
  },
  { pattern: /\b(pip|pip3)\s+install\b/, reason: { zh: "装包", en: "package installation" } },
  {
    pattern: /\b(apt|apt-get|yum|dnf)\s+(install|remove|purge|upgrade)\b/,
    reason: { zh: "装包", en: "package installation" },
  },
  { pattern: /\bgem\s+install\b/, reason: { zh: "装包", en: "package installation" } },
  // Round-68 (Bypass 5): `cargo install <crate>` runs the crate's
  // build.rs at compile time — arbitrary code execution as the user,
  // same risk class as npm/pip install. `cargo build` / `cargo test`
  // stay allowed (local project compilation). Mirror of Rust
  // `OP_CARGO_RE` in safety.rs.
  { pattern: /\bcargo\s+(install|uninstall|add)\b/, reason: { zh: "装包", en: "package installation" } },
  // Round-68 (Bypass 5): rustup downloads + installs toolchain /
  // component binaries; `self update` / `update` replace the toolchain
  // itself. Read-only queries (`rustup show` / `which` / `toolchain
  // list`) stay allowed. Mirror of Rust `OP_RUSTUP_RE` in safety.rs.
  {
    pattern: /\brustup\s+(toolchain\s+install|component\s+add|self\s+update|update)\b/,
    reason: { zh: "Rust 工具链变更", en: "Rust toolchain change" },
  },
  // Git 状态变更(只拦写操作,git log/status/diff/show 不拦)
  {
    pattern: /\bgit\s+(push|pull|merge|rebase|reset|clean|commit|cherry-pick|revert)\b/,
    reason: { zh: "Git 状态变更", en: "Git state change" },
  },
  {
    pattern: /\bgit\s+branch\s+(-[dD]|--delete)\b/,
    reason: { zh: "Git 状态变更", en: "Git state change" },
  },
  {
    pattern: /\bgit\s+tag\s+(-[dD]|--delete)\b/,
    reason: { zh: "Git 状态变更", en: "Git state change" },
  },
  {
    pattern: /\bgit\s+stash\s+(drop|pop|apply)\b/,
    reason: { zh: "Git 状态变更", en: "Git state change" },
  },
  // macOS
  {
    pattern: /\bdefaults\s+(write|delete)\b/,
    reason: { zh: "改 macOS 偏好", en: "changing macOS preferences" },
  },
  { pattern: /\bcsrutil\b/, reason: { zh: "改系统完整性", en: "changing system integrity" } },
  { pattern: /\bspctl\b/, reason: { zh: "改 Gatekeeper", en: "changing Gatekeeper" } },
  // 通用:osascript 太万能,直接拦
  {
    pattern: /\bosascript\b/,
    reason: { zh: "osascript 可执行任意操作", en: "osascript can execute arbitrary operations" },
  },
  // ─── Windows 状态变更面(Windows 移植 Phase 1b,两平台并集)────────
  //
  // 与 DANGEROUS 的分层语义:DANGEROUS = 破坏性/不可逆,OPERATION =
  // 系统状态变更(让用户自己在 terminal 跑)。三层在 run_shell 都是硬
  // 拒,分层只影响 deny 前缀与提示文案。以下 PowerShell cmdlet 全是
  // 状态变更(杀进程/停服务/写文件/增删移文件),放 OPERATION。
  // Mirror of Rust safety.rs 的 OP_PS_* 表(顺序一致)。
  {
    pattern: /\b(stop|restart)-process\b/i,
    reason: { zh: "杀进程 (Stop/Restart-Process)", en: "killing processes (Stop/Restart-Process)" },
  },
  {
    pattern: /\b(stop|start|restart)-service\b/i,
    reason: {
      zh: "服务启停 (Stop/Start/Restart-Service)",
      en: "service start/stop (Stop/Start/Restart-Service)",
    },
  },
  {
    pattern: /\b(set-content|add-content|out-file)\b/i,
    reason: {
      zh: "写文件 (Set/Add-Content / Out-File)",
      en: "file write (Set/Add-Content / Out-File)",
    },
  },
  {
    pattern: /\b(new-item|rename-item|move-item|copy-item)\b/i,
    reason: {
      zh: "文件系统变更 (New/Rename/Move/Copy-Item)",
      en: "filesystem mutation (New/Rename/Move/Copy-Item)",
    },
  },
];

export interface SafetyCheck {
  safe: boolean;
  reasons: string[];
}

const MAX_RECURSION_DEPTH = 3;

export interface SafetyOptions {
  /** CWD 根目录(已 expandHome)。空字符串表示不检测 CWD。 */
  root?: string;
  /**
   * $HOME,用于 expandHome 兜底。
   *
   * 在 Tauri WebView 里 `process.env.HOME` 恒为 ""(process 不存在),所以
   * 调用方 **必须** 显式从 `getHomeDir()` 拿 home 再传进来。
   * 留空或不传时,CWD 检测照样跑,但所有 `~/...` 路径会被 `expandHome`
   * 当成裸绝对路径处理,可能误报(已知 trade-off —— 锁在 cwdGuard.test.ts
   * "home='' is FALSE-FLAGGED as escape" 里)。
   */
  home?: string;
  /**
   * deny 人话标签语言(2026-10-06 本地化 Phase R4,mirror of Rust
   * `SafetyOptions.locale`)。显式传入优先;缺省跟随当前 UI locale
   * (`useStore.getState().locale` —— 与 Rust 侧 `ChatOptions.locale`
   * 同源,store.ts v20 字段),再兜底 zh-CN。
   *
   * audit judge 回放(auditEval.ts::createDefaultReplayer)不显式传
   * locale:录制侧(Rust run_shell)按会话 UI 语言落 reason,回放侧
   * 按评审时 UI 语言重放 —— 同机同语言下双侧一致;录制后切换 UI
   * 语言会让 safety 类 reason 的人话部分跨语言,`normalizeReason`
   * 只剥 `[stage:sub]` 前缀不翻译人话,此时会报 reason-mismatch
   * (已知边界,见 docs/PRIVACY.md)。decision / stage 比对不受语言
   * 影响。
   */
  locale?: Locale;
}

export function checkCommandSafety(
  command: string,
  opts: SafetyOptions = {},
): SafetyCheck {
  // locale 在顶层解析一次,递归层透传(与 Rust `check_inner` 的
  // `opts.locale` 同口径)。
  const locale = opts.locale ?? useStore.getState().locale ?? DEFAULT_LOCALE;
  return checkInner(command, 0, opts, locale);
}

function checkInner(
  command: string,
  depth: number,
  opts: SafetyOptions,
  locale: Locale,
): SafetyCheck {
  const reasons: string[] = [];

  // 1. 字面扫描
  // Round-67 (T10) TS mirror of Rust `safety.rs::check_inner`:
  // each emitted reason carries `[safety:dangerous]` prefix so the LLM
  // system prompt + audit judge can grep on the subcategory. Mirrors
  // the Rust call `format_deny_reason(DenySubcategory::Dangerous, reason)`.
  // Phase R4:label 按 locale 取 zh/en。
  for (const { pattern, reason } of DANGEROUS_PATTERNS) {
    if (pattern.test(command)) pushSafetyReason(reasons, "Dangerous", reason, locale);
  }

  // 1b. LLM 专属:REPL 扫描(2026-06-11 加的,见 run_shell 设计 spec)
  for (const { pattern, reason } of REPL_PATTERNS) {
    if (pattern.test(command)) pushSafetyReason(reasons, "Repl", reason, locale);
  }

  // 1c. LLM 专属:启动 / 操作类扫描
  for (const { pattern, reason } of OPERATION_PATTERNS) {
    if (pattern.test(command)) pushSafetyReason(reasons, "Operation", reason, locale);
  }

  // 2. 抽子串 + 递归(到深度上限停)
  if (depth < MAX_RECURSION_DEPTH) {
    const subs = extractShellSubstrings(command);
    for (const sub of subs) {
      const r = checkInner(sub, depth + 1, opts, locale);
      for (const reason of r.reasons) {
        if (!reasons.includes(reason)) reasons.push(reason);
      }
    }
  }

  // 3. CWD 越界检测(只在顶层跑,避免对子串误报)
  //
  // `home` 必须是调用方显式传入 —— Tauri WebView 里 `process.env.HOME` 恒为 "",
  // 之前 (2026-06-17 之前) 的 process.env 兜底在生产环境永远拿不到值,boot 期间
  // 会把所有 ~/foo 错误地 expand 成 /foo 然后判越界(见 cwdGuard.test.ts
  // "home='' is FALSE-FLAGGED as escape" 锁定的行为)。
  //
  // 修法:调用方在 await resolveHome() 之后把结果通过 opts.home 传进来:
  //   - auditEval.ts::runEvaluation 顶层 await resolveHome() 一次,灌进
  //     createDefaultReplayer(home) 闭包
  //   - tests 直接传 home: "/Users/example" 之类的 fixture
  if (depth === 0) {
    const storeRoot = useStore.getState().shell.cwd;
    const root = opts.root ?? (storeRoot ? storeRoot : "");
    const home = opts.home ?? "";
    if (root) {
      const expandedRoot = expandHome(root, home);
      const cwdCheck = checkPathEscapes(command, expandedRoot, home);
      for (const reason of cwdCheck.reasons) {
        if (!reasons.includes(reason)) reasons.push(reason);
      }
    }
  }

  return { safe: reasons.length === 0, reasons };
}
