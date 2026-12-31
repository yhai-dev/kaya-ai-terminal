import { describe, it, expect } from "vitest";
import { checkPathEscapes, expandHome, extractShellSubstrings } from "../cwdGuard";

const HOME = "/Users/example";
const ROOT = `${HOME}/.kaya`;

describe("expandHome", () => {
  it("expands leading ~", () => {
    expect(expandHome("~/foo", HOME)).toBe(`${HOME}/foo`);
  });
  it("expands bare ~ to home (so checkInner can compare against root)", () => {
    expect(expandHome("~", HOME)).toBe(HOME);
  });
  it("expands ~/ with trailing slash to home/", () => {
    // ~/ 是个常见写法(用户填 cwd 时写 ~/ 而不是 ~)
    expect(expandHome("~/", HOME)).toBe(`${HOME}/`);
  });
  it("expands deep ~/foo/bar/baz chains", () => {
    expect(expandHome("~/foo/bar/baz", HOME)).toBe(`${HOME}/foo/bar/baz`);
  });
  it("leaves absolute paths alone", () => {
    expect(expandHome("/etc/passwd", HOME)).toBe("/etc/passwd");
  });
  it("leaves relative paths alone", () => {
    expect(expandHome("foo/bar", HOME)).toBe("foo/bar");
  });
  it("leaves ~user (other user) alone — only bare ~ and ~/... expand", () => {
    // cwdGuard 故意只展开 ~ 和 ~/... —— ~user 是 zsh 展开的"其他用户的 home",
    // 真实路径会变成 /Users/<user>,跟当前 root 没可比性,放行让 checkInner 单独处理。
    expect(expandHome("~root", HOME)).toBe("~root");
    expect(expandHome("~root/.ssh", HOME)).toBe("~root/.ssh");
  });
  it("leaves empty string alone", () => {
    expect(expandHome("", HOME)).toBe("");
  });
  it("documents the empty-home edge case (not a graceful no-op)", () => {
    // expandHome 不像 cwdUtil.expandTilde 那样 "if (!home) return p"。
    // 当 home='' 时:`~/foo` → '/foo'、`~` → ''。意味着 safety 在 boot 期间
    // home 还没解析好时,可能把 ~/... 误判成绝对路径越界。这是已知的
    // (auditEval 的 deterministic replay 也用同一个路径,假设 home 已就绪)。
    // 调用方负责保证 home 已经在调 checkPathEscapes 之前被解析好
    // —— 见 llm.ts 里 `await resolveHome()` 的 pattern (cwdGuard 之外的修法)。
    expect(expandHome("~/foo", "")).toBe("/foo");
    expect(expandHome("~", "")).toBe("");
  });
  it("does NOT touch a ~ embedded mid-path", () => {
    // 只认前导 ~。中间出现 ~ 是合法目录名的一部分(罕见)。
    expect(expandHome("/tmp/~weird", HOME)).toBe("/tmp/~weird");
  });
  it("treats paths starting with ~~ or ~. as not-tilde (no expansion)", () => {
    // ~~foo、~.foo 都不是 ~ 展开的语法形式,放行。
    expect(expandHome("~~foo", HOME)).toBe("~~foo");
    expect(expandHome("~.foo", HOME)).toBe("~.foo");
  });
});

describe("checkPathEscapes — ~/ integration with expandHome", () => {
  // cwdGuard 在 checkInner 里调 expandHome,所以 ~/foo 命中绝对路径后的
  // inRoot 比较;这里是端到端断言。
  it("cd ~/foo into a subdir of HOME is safe (root is inside HOME)", () => {
    const r = checkPathEscapes(`cd ${ROOT}/sub`, ROOT, HOME);
    expect(r.safe).toBe(true);
  });
  it("cd ~/other_user_workspace escapes when other_user_workspace is OUTSIDE root", () => {
    // ~/other 展开成 /Users/example/other —— 不在 ~/.kaya 子树下 → escape
    const r = checkPathEscapes("cd ~/other", ROOT, HOME);
    expect(r.safe).toBe(false);
    expect(r.reasons.some((s) => /cd '~\/other'/.test(s))).toBe(true);
  });
  it("redirect to ~/other escapes when ~/other is outside root", () => {
    const r = checkPathEscapes("> ~/other", ROOT, HOME);
    expect(r.safe).toBe(false);
  });
  it("redirect to ~/ROOT_NAME is safe (within root)", () => {
    const r = checkPathEscapes(`> ~/${ROOT.split("/").pop()}`, ROOT, HOME);
    expect(r.safe).toBe(true);
  });
  it("rm ~/other escapes when outside root", () => {
    const r = checkPathEscapes("rm -rf ~/other", ROOT, HOME);
    expect(r.safe).toBe(false);
  });
  it("home='' (unresolved) — cd ~/other is FALSE-FLAGGED as escape", () => {
    // 已知行为:expandHome 在 home='' 时把 `~/other` 错误地变成 `/other`,
    // 然后 checkInner 在 `/other` 上做 inRoot 比较 → false → 报 escape。
    // 这是过度保守(可能把 boot 期间的合法 cd 误报),不是漏报 —— 安全方向上
    // 可接受。修法是调用方在调 checkCommandSafety 前先 await resolveHome()
    // (见 llm.ts 的 pattern);cwdGuard 自己不修这个,避免引入"home 已就绪"的
    // 隐式契约。reasons 里报的 target 是原始 `~/other`(expandHome 只在内部
    // 路径比对时用,不在 error 字符串里),不是 `/other`。
    const r = checkPathEscapes("cd ~/other", ROOT, "");
    expect(r.safe).toBe(false);
    expect(r.reasons.some((s) => s.includes("cd '~/other'"))).toBe(true);
  });
});

describe("checkPathEscapes — safe commands", () => {
  const safe: Array<[string, string]> = [
    ["ls", "ls"],
    ["cat /etc/hosts", "read access is allowed"],
    ["cd src", "relative cd"],
    ["cd ./subdir", "relative cd with ./"],
    ["> out.log", "relative redirect"],
    ["mv foo bar", "relative mv"],
    [`cd ${ROOT}/sub`, "cd into root subdir"],
    [`> ${ROOT}/out.log`, "redirect into root"],
    ["", "empty command"],
  ];
  for (const [cmd, why] of safe) {
    it(`safe: ${cmd} (${why})`, () => {
      const r = checkPathEscapes(cmd, ROOT, HOME);
      expect(r.safe).toBe(true);
      expect(r.reasons).toEqual([]);
    });
  }
});

describe("checkPathEscapes — cd escapes", () => {
  const cases: Array<[string, RegExp]> = [
    ["cd /etc", /cd '\/etc'/],
    ["cd /", /cd '\/'/],
    ["cd ~", /cd '~'/],
    ["cd ~/foo", /cd '~\/foo'/],
    ["cd ..", /cd '\.\.'/],
    ["cd ../foo", /cd '\.\.'/],
    ['cd "../sibling"', /cd '\.\.\/sibling'/],
  ];
  for (const [cmd, re] of cases) {
    it(`escape: ${cmd}`, () => {
      const r = checkPathEscapes(cmd, ROOT, HOME);
      expect(r.safe).toBe(false);
      expect(r.reasons.some((s) => re.test(s))).toBe(true);
    });
  }
});

describe("checkPathEscapes — redirect escapes", () => {
  const cases: string[] = ["> /etc/x", ">> /tmp/x", "echo hi | tee /etc/x"];
  for (const cmd of cases) {
    it(`escape: ${cmd}`, () => {
      const r = checkPathEscapes(cmd, ROOT, HOME);
      expect(r.safe).toBe(false);
    });
  }
});

describe("checkPathEscapes — rm/mv/cp/ln escapes", () => {
  const cases: string[] = [
    "rm /etc/x",
    "mv foo /tmp/x",
    "cp -r . /tmp/x",
    "ln -s /etc/passwd .",
  ];
  for (const cmd of cases) {
    it(`escape: ${cmd}`, () => {
      const r = checkPathEscapes(cmd, ROOT, HOME);
      expect(r.safe).toBe(false);
    });
  }
});

describe("checkPathEscapes — sub-shell escapes (3-layer recursion)", () => {
  const cases: string[] = [
    `bash -c "cd /etc"`,
    `cat <<EOF\nrm /etc/x\nEOF`,
    `$(echo cd /etc)`,
    "`cd /etc`",
  ];
  for (const cmd of cases) {
    it(`escape: ${cmd.replace(/\n/g, "\\n")}`, () => {
      const r = checkPathEscapes(cmd, ROOT, HOME);
      expect(r.safe).toBe(false);
    });
  }
});

describe("checkPathEscapes — known trade-offs", () => {
  it("4-layer nested escape IS caught by loose matching on extracted body (cd is a substring in 'echo cd /etc')", () => {
    // spec 原本认为这是 3 层递归上限的 trade-off,但 loose matching 在
    // extractShellSubstrings 抽出的子串体 `echo cd /etc` 上也命中,等于额外兜底。
    // 这反而更安全:即使 LLM 想用嵌套 $() 逃逸,也会被拦下。
    const cmd = "$(echo $(echo $(echo cd /etc)))";
    const r = checkPathEscapes(cmd, ROOT, HOME);
    expect(r.safe).toBe(false);
  });
  it("reasons are deduped", () => {
    // 同一个 cd /etc 出现多次(虽然实际不会)只报一次
    const r = checkPathEscapes("cd /etc; cd /etc; cd /etc", ROOT, HOME);
    const matches = r.reasons.filter((s) => s.includes("cd '/etc'"));
    expect(matches.length).toBe(1);
  });
});

describe("checkPathEscapes — tee / rm / mv / cp / ln paths", () => {
  // Branch coverage for the "redirect" and "destructive-verb" paths
  // in checkPathEscapes. The previous test suite only exercised the
  // cd branch, leaving the tee/rm/mv/cp/ln regex matchers and their
  // `if (target.startsWith(...))` early-continue guard uncovered.

  it("redirect to absolute path inside root is allowed", () => {
    const r = checkPathEscapes(`echo x > ${ROOT}/out.log`, ROOT, HOME);
    expect(r.safe).toBe(true);
  });

  it("tee to absolute path outside root is denied", () => {
    const r = checkPathEscapes(`echo x | tee /etc/passwd`, ROOT, HOME);
    expect(r.safe).toBe(false);
    expect(r.reasons.some((s) => s.startsWith("tee"))).toBe(true);
  });

  it("rm of relative path is allowed (no absolute / ~ start)", () => {
    // The `if (!target.startsWith("/") && !target.startsWith("~/")) continue`
    // guard fires — we don't try to expand relative paths.
    const r = checkPathEscapes(`rm -f ./build/temp.log`, ROOT, HOME);
    expect(r.safe).toBe(true);
  });

  it("rm of absolute path inside root is allowed", () => {
    const r = checkPathEscapes(`rm -f ${ROOT}/temp.log`, ROOT, HOME);
    expect(r.safe).toBe(true);
  });

  it("rm of absolute path outside root is denied", () => {
    const r = checkPathEscapes(`rm -rf /etc/passwd`, ROOT, HOME);
    expect(r.safe).toBe(false);
    expect(r.reasons.some((s) => s.startsWith("rm"))).toBe(true);
  });

  it("rm of ~/ path outside root is denied", () => {
    const r = checkPathEscapes(`rm -rf ~/secrets.txt`, ROOT, HOME);
    expect(r.safe).toBe(false);
  });
});

describe("extractShellSubstrings — heredoc / $() / backtick / eval-bash", () => {
  // Branch coverage for the 4 separate regex passes in
  // extractShellSubstrings. Most existing tests rely on the path-escape
  // detection (which recursively calls into extractShellSubstrings),
  // but they all use the same patterns — these dedicated tests
  // exercise the 4 entry branches individually.

  it("heredoc body is extracted", () => {
    const subs = extractShellSubstrings(`cat <<EOF\nfoo bar\nEOF`);
    expect(subs).toContain("foo bar");
  });

  it("$() subshell body is extracted", () => {
    const subs = extractShellSubstrings(`echo $(pwd)`);
    expect(subs).toContain("pwd");
  });

  it("backtick subshell body is extracted", () => {
    const subs = extractShellSubstrings("echo `pwd`");
    expect(subs).toContain("pwd");
  });

  it("eval bash -c body is extracted", () => {
    const subs = extractShellSubstrings(`eval bash -c 'rm -rf /'`);
    expect(subs).toContain("rm -rf /");
  });

  // Script-interpreter eval-bodies (2026-06-23 mirror of the Rust
  // extract_eval_like_bodies expansion). Without these, the audit
  // judge's deterministic replay would miss `python -c "..."` /
  // `node -e "..."` bodies, producing decision-mismatch drift on
  // every recorded session that uses a script interpreter.
  // The expected body is the full quoted content (not a substring) —
  // the safety gate's recursive scan then re-scans the body, and any
  // dangerous patterns inside (`rm -rf /`, `sudo …`, etc.) are caught
  // by the DANGEROUS_PATTERNS table.
  it.each([
    [`python -c "import os; os.system('rm -rf /')"`, `import os; os.system('rm -rf /')`],
    [`python3 -c "import os; os.system('rm -rf /')"`, `import os; os.system('rm -rf /')`],
    [
      `node -e "require('child_process').exec('rm -rf /')"`,
      `require('child_process').exec('rm -rf /')`,
    ],
    [`ruby -e 'system("rm -rf /")'`, `system("rm -rf /")`],
    [`perl -e "system('rm -rf /')"`, `system('rm -rf /')`],
    [`php -r "system('rm -rf /');"`, `system('rm -rf /');`],
    [
      `node --eval "require('child_process').exec('rm -rf /')"`,
      `require('child_process').exec('rm -rf /')`,
    ],
  ])("script-interpreter body: %s → %s", (cmd, expectedBody) => {
    const subs = extractShellSubstrings(cmd);
    expect(subs).toContain(expectedBody);
  });

  it("dedupes identical substrings across patterns", () => {
    // The same string appears via two paths: $() and backtick.
    // The seen Set should keep only one entry.
    const subs = extractShellSubstrings(`echo $(echo x) \`echo x\``);
    const xCount = subs.filter((s) => s === "echo x").length;
    expect(xCount).toBe(1);
  });

  it("dedupes identical heredoc bodies (line 136 branch)", () => {
    // Two heredocs with the same body — `seen` Set must keep one entry.
    const subs = extractShellSubstrings(
      `cat <<EOF\ndup body\nEOF\nsed <<EOF\ndup body\nEOF`,
    );
    const bodyCount = subs.filter((s) => s === "dup body").length;
    expect(bodyCount).toBe(1);
  });

  it("dedupes identical $() bodies (line 144 branch)", () => {
    // Same $() body appearing twice — once deduped via `seen`.
    const subs = extractShellSubstrings(`echo $(echo dup) && echo $(echo dup)`);
    const dupCount = subs.filter((s) => s === "echo dup").length;
    expect(dupCount).toBe(1);
  });

  it("dedupes identical eval-bash bodies (line 160 branch)", () => {
    // Same eval-bash body appearing twice — once deduped via `seen`.
    const subs = extractShellSubstrings(
      `eval bash -c 'rm dup' && eval bash -c 'rm dup'`,
    );
    const dupCount = subs.filter((s) => s === "rm dup").length;
    expect(dupCount).toBe(1);
  });

  it("skips empty heredoc body (line 135-139 guard)", () => {
    // `s && !seen.has(s)` — when the captured group is undefined or empty
    // after trim, the entry is skipped.
    const subs = extractShellSubstrings(`cat <<EOF\n\nEOF`);
    // Empty body after trim — should not appear in output.
    expect(subs).toEqual([]);
  });
});

describe("checkPathEscapes — empty input", () => {
  it("returns safe:true for empty command (line 178 branch)", () => {
    const r = checkPathEscapes("", ROOT, HOME);
    expect(r.safe).toBe(true);
    expect(r.reasons).toEqual([]);
  });
});

describe("checkPathEscapes — mv/cp/ln relative-path guard", () => {
  // The "destructive verb" regex (rm/mv/cp/ln) has its own
  // `if (!target.startsWith("/") && !target.startsWith("~/")) continue`
  // guard distinct from cd's. Lock each of mv / cp / ln to make sure
  // the relative-path branch returns safe (the check is path-scope
  // specific, not verb-specific).
  const safeRelativeCmds = [
    "mv -f ./build/old ./build/new",
    "cp -r ./build ./build-bak",
    "ln -s ./build ./build-link",
  ];
  for (const cmd of safeRelativeCmds) {
    it(`relative-path ${cmd} is allowed`, () => {
      const r = checkPathEscapes(cmd, ROOT, HOME);
      expect(r.safe).toBe(true);
    });
  }
});

describe("extractShellSubstrings — backtick dedup branch (line 152)", () => {
  it("dedupes identical backtick bodies", () => {
    const subs = extractShellSubstrings("echo `echo dup` && echo `echo dup`");
    const dupCount = subs.filter((s) => s === "echo dup").length;
    expect(dupCount).toBe(1);
  });
});
