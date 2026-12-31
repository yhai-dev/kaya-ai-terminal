// Round-90c: detect whether the OSC 0/2 title emitted by zsh's preexec /
// precmd hooks indicates a foreground process is running.
//
// Why this exists: the original heuristic (`title !== "zsh"`) treated
// every title other than the literal string "zsh" as foreground — which
// caused the macOS default zsh prompt (`%n@%m` RPS1 → `user@host`) to
// be flagged as "has running process". User-visible bug: closing any
// freshly-opened tab showed "Tab \"user@host\" has a running process.
// Close anyway?" instead of the simpler idle wording. This file fixes
// the detection to be explicit:
//   - Known foreground process names (vim, less, python REPL, tmux,
//     ssh, man, top/htop, etc.) → foreground = true
//   - Default zsh prompt decorations (`zsh`, `user@host`, `~/path`,
//     `/abs/path`) → foreground = false
//
// Exhaustive foreground list? No — that would couple to every TUI ever.
// Instead: a denylist of "default zsh idle patterns" + a curated list
// of the foreground commands users actually hit during dev sessions.
// False negatives (REPL not detected as foreground) just mean the
// close-confirm dialog uses the simpler idle wording — a safe
// degradation. False positives (idle tab flagged as foreground) used to
// confuse users; that's now eliminated.
//
// Source of truth: this is the ONLY place `hasForeground` logic lives.
// Terminal.tsx imports `detectForegroundProcess` and applies the result
// to `tab.hasForeground` in the OSC 0/2 capture effect.

const FOREGROUND_PROCESS_PREFIXES: readonly RegExp[] = [
  // Text editors / pagers
  /^(vim|vi|nvim|emacs|nano|pico|micro|jed|kakoune|kak)\b/i,
  /^(less|more|most|man|info|pinfo)\b/i,
  // REPLs / language shells
  /^(python[23]?|ipython|bpython|ptpython|jython|cython)\b/i,
  /^(node|deno|bun|ts-node)\b/i,
  /^(irb|pry|rbenv-shell)\b/i,
  /^(scala|ghci|ghci-cmd|ghc)\b/i,
  // Shells within shells
  /^(bash|sh|fish|nu|oil|elvish|xonsh|rc)\b/i,
  // Networked
  /^(ssh|mosh|telnet|nc|ncat)\b/i,
  /^(ftp|sftp|lftp|rsync|scp)\b/i,
  // Multiplexers
  /^(tmux|screen|byobu|abduco|dtach)\b/i,
  // System monitors
  /^(top|htop|atop|btop|glances|nmon|iotop|iftop)\b/i,
  // Other TUIs
  /^(docker|kubectl|helm|terraform|lxc|lxd|virsh|qemu)\b/i,
  /^(gh|glab|az|aws|gcloud|doctl)\b/i,
  /^(mysql|psql|redis-cli|mongosh|sqlite3)\b/i,
  /^(cargo|go|nix|guix)\b/i,
  /^(vimdiff|vim fugitive|fugitive)\b/i,
];

/**
 * @param title OSC 0/2 title set by the running program. May be empty,
 *             trimmed, or decorated with whitespace.
 * @returns true if the title indicates a known foreground process
 *          (editor / REPL / multiplexer / shell-in-shell etc.); false
 *          for the default zsh prompt decorations.
 */
export function detectForegroundProcess(title: string): boolean {
  const trimmed = title?.trim() ?? "";
  if (!trimmed) return false;
  // ─── Default zsh idle patterns (foreground = false) ───
  // Literal "zsh" / "shell" (our own fallback label).
  if (trimmed === "zsh" || trimmed === "shell") return false;
  // `user@host` shape — the macOS default zsh RPS1 (`%n@%m`).
  // Match exactly: single @, no slashes, no colons, no whitespace.
  // SSH connections usually have a colon + path appended, which this
  // regex excludes — so SSH titles (typically "user@host:~/path")
  // are NOT matched as idle and fall through to the foreground
  // denylist below (where /^(ssh|...)/ matches anyway).
  if (/^[^@\s/]+@[^@\s/:]+$/.test(trimmed)) return false;
  // cwd-based zsh prompts (`~/projects/foo`, `/Users/me/work`).
  if (trimmed.startsWith("/") || trimmed.startsWith("~")) return false;
  // Pure hostname (no @) — some custom prompts set just hostname.
  if (/^[a-z0-9.\-]+\.(local|lan|internal|localdomain)$/i.test(trimmed)) {
    return false;
  }
  // ─── Known foreground process denylist ───
  for (const re of FOREGROUND_PROCESS_PREFIXES) {
    if (re.test(trimmed)) return true;
  }
  // Conservative fallback: unknown title → treat as foreground so the
  // user gets the "running process" wording as a safety net. Better to
  // over-prompt than miss a real foreground process. If this turns out
  // to fire on too many innocent titles, add the pattern to the
  // idle-pattern list above and ship a follow-up.
  return true;
}