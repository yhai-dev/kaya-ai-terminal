//! Configure the user-PTY `CommandBuilder` with all required env vars.
//!
//! Originally a `pub(crate) fn` in `src-tauri/src/pty.rs`. Moved here
//! in Task 4 of the kaya-cli refactor so the future kaya-cli
//! binary can also use it (the CLI TUI pane creates its own
//! `portable-pty` session).
//!
//! Three knobs:
//!
//! - **TERM** — must be set explicitly. The packaged `.app` is launched
//!   by launchd (or by double-clicking in Finder), neither of which
//!   provides a controlling terminal, so the parent process's `TERM` is
//!   unset and the spawned `zsh -l` would inherit nothing. Without
//!   `TERM`, zsh's line editor (zle) refuses to initialize its keymap
//!   and prints "TERM environment variable not set." to the prompt —
//!   arrow keys and delete (escape sequences) stop working. Inherit
//!   from the parent when available (dev mode `npm run tauri dev`
//!   launches from a real terminal) and fall back to `xterm-256color`
//!   otherwise (matches the xterm.js frontend's protocol; terminfo
//!   entry is present on every macOS system).
//!
//! - **LC_ALL / LANG / LC_CTYPE** — must be set to a UTF-8 locale. The
//!   packaged `.app` parent process has no locale (launchd / Finder
//!   double-click don't inherit one), so the child `zsh -l` would run
//!   in the C/POSIX locale. In C/POSIX, `stty`'s default output
//!   post-processing renders every high byte (0x80-0xFF) as a `@^X`
//!   control-char glyph — so a file with Chinese comments
//!   (e.g. `cat ~/.ssh/config`) prints as garbled escape-style output
//!   instead of the actual UTF-8 characters. Inherit `LC_ALL` (then
//!   `LANG`) from the parent when present, fall back to `en_US.UTF-8`
//!   otherwise (universally present on every macOS system).
//!
//! - **YUNHOU_TERMINAL=1** — marker for shell scripts and the
//!   post-create `cd` anchor in `App.tsx`.
//!
//! - **YH_CWD** — locked-root cwd the LLM `probe_env` reports. See
//!   `crate::pty::env::resolve_yh_cwd` for the resolution rules.
//!
//! Round-80 also introduces `configure_pty_no_echo()` — kernel-level
//! suppression of `ECHO` on the PTY master fd so the post-spawn
//! `writeToShell` init commands (cwd anchor + preexec/precmd hooks)
//! don't paint visible noise across xterm. See that function's docs
//! for why this can't be done from inside the user-facing shell.
//!
//! Windows 移植 Phase 2(2026-08-24):TERM / LC_* 两个 knob 是 macOS
//! launchd 无 TTY 特有问题,函数体内已 `#[cfg(unix)]` 整块跳过;Windows
//! 上本函数只注入 `YUNHOU_TERMINAL` / `YH_CWD`。下方测试模块同样
//! unix-only(zsh spawn + nix termios 都是 unix 前提)。

use portable_pty::{CommandBuilder, MasterPty};

use crate::pty::env::resolve_yh_cwd;

/// Configure the user-PTY `CommandBuilder` with all required env vars.
/// See module docs for the per-var rationale.
pub fn configure_pty_command(cmd: &mut CommandBuilder, cwd: Option<&str>) {
    // Windows 移植 Phase 2(2026-08-24):TERM / LC_* 注入整块 unix-only。
    // 这组注入解决的是 macOS launchd 无 TTY 特有问题(launchd 最小 env:
    // 无 TERM → zsh zle 不初始化;无 locale → C/POSIX 下高字节渲染成
    // @^X 乱码)。Windows GUI 进程从 Explorer 继承完整用户环境,且
    // ConPTY / PowerShell 不读 TERM / LC_*(控制台编码由 per-tab
    // init.ps1 的 [Console]::OutputEncoding 处理,见 pty_tauri.rs)。
    #[cfg(unix)]
    {
        // Treat the empty string the same as unset: `std::env::var` returns
        // `Ok("")` for an empty value rather than an error, but zle still
        // can't initialize against an empty `TERM`. Some headless / CI
        // environments export `TERM=""` (not unset), so the fallback must
        // cover both shapes.
        let term = std::env::var("TERM")
            .ok()
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "xterm-256color".to_string());
        cmd.env("TERM", &term);

        // Locale: same empty-string-treated-as-unset pattern as TERM. Some
        // headless / CI envs export `LC_ALL=""` rather than unsetting it,
        // and `std::env::var` returns `Ok("")` rather than Err in that
        // case — zsh would then run in the empty locale (== C), and
        // UTF-8 output gets re-rendered as @^X control-char glyphs.
        let locale = std::env::var("LC_ALL")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| std::env::var("LANG").ok().filter(|s| !s.is_empty()))
            .unwrap_or_else(|| "en_US.UTF-8".to_string());
        cmd.env("LC_ALL", &locale);
        cmd.env("LANG", &locale);
        cmd.env("LC_CTYPE", &locale);
    }

    cmd.env("YUNHOU_TERMINAL", "1");
    cmd.env("YH_CWD", resolve_yh_cwd(cwd));
}

/// Disable TTY line-discipline `ECHO` on the PTY master fd.
///
/// Round-80 (2026-07-07) — user-reported regression
/// `创建新窗口的时候,打这些乱七八糟的干嘛?`:
///
/// `terminalTabs.ts::writeCwdAnchor` + `writeZshHooks` raw-write
/// `cd "<path>"` + `preexec() { ... }; precmd() { ... }` to the new
/// PTY during `createTab` (see `terminalTabs.ts::createTab`). The PTY
/// starts with kernel-default `ECHO` on (cooked mode, canonical), so
/// each input byte that flows master-write → slave-stdin also gets
/// echoed back through the line discipline to master-read → xterm,
/// rendering both the `cd` and the multi-line function source as
/// visible noise across the terminal on every new tab.
///
/// **Why this can't be done from inside the shell:** the line
/// discipline echoes each character as it arrives, BEFORE the
/// reading process (zsh) ever sees the line. Writing
/// `stty -echo; cd ...\nstty echo\n` via `writeToShell` doesn't help
/// — the bytes of `stty -echo` have already been echoed by the time
/// zsh processes the line. The only reliable fix is to flip `ECHO`
/// off on the master fd before `spawn_command` so the init bytes
/// don't reach the echo path at all.
///
/// **Why disabling ECHO for the whole session is fine:** kaya's
/// Terminal.tsx uses a transparent `<textarea>` overlay for input
/// (round-65 IME-overlay architecture). The overlay itself displays
/// the user's typed characters locally — the TTY ECHO was always just
/// a redundant visual mirror. Programs that need a raw TTY (vim,
/// less, full-screen `ssh`) take over the line discipline themselves
/// via their own `tcsetattr` calls, so this default doesn't affect
/// them. After the init writes finish, the frontend re-enables ECHO
/// via `stty echo\n` so pasted blocks and quirky interactive tools
/// still see a normal-cooked TTY.
///
/// **Why this clears four bits, not just one:** kernel line discipline
/// `ECHO` (L_ECHO) controls echoing of regular characters; clearing it
/// alone still allows echoing under ECHOE (erase-edit
/// backspace-display), ECHOK (line-kill display), and ECHONL
/// (echo-newline even when ECHO is off). We clear all four to make
/// sure absolutely nothing from input lands back on master-read.
///
/// Returns `Err` if the master fd isn't accessible (Windows ConPTY,
/// or some hardened sandbox) — `openpty` callers should treat that as
/// a best-effort hint and not block session creation on it. The
/// post-spawn init writes will then echo (user-visible noise), but
/// the session still works.
///
/// `#[cfg(unix)]` because the underlying `libc::tcgetattr` /
/// `tcsetattr` are POSIX; macOS + Linux are the only supported
/// platforms for the Tauri macOS app.
#[cfg(unix)]
pub fn configure_pty_no_echo(master: &dyn MasterPty) -> Result<(), String> {
    let Some(fd) = master.as_raw_fd() else {
        return Err("MasterPty::as_raw_fd returned None".to_string());
    };
    // SAFETY: `fd` is the master PTY fd borrowed from portable-pty's
    // MasterPty impl (Unix impl caches the raw fd); see
    // `portable-pty-0.9.0::unix.rs::MasterPty::as_raw_fd`'s
    // contract — caller must not close the fd.
    let mut termios = unsafe { std::mem::zeroed::<libc::termios>() };
    // SAFETY: same fd borrowed for a tcgetattr that doesn't keep
    // state; the kernel copies current termios into our struct.
    let rc = unsafe { libc::tcgetattr(fd, &mut termios) };
    if rc != 0 {
        return Err(format!("tcgetattr failed: rc={rc}"));
    }
    // Clear all four echo-related LFLAGS. Setting them to 0 instead
    // of "leave others alone" is intentional — the bits we want off
    // are the only ones we touch, but writing the whole LFLAG would
    // also clear ISIG / ICANON, which would break zsh's line editor.
    termios.c_lflag &= !(libc::ECHO | libc::ECHOE | libc::ECHOK | libc::ECHONL);
    // SAFETY: tcsetattr with TCSANOW applies immediately and the
    // termios struct is fully initialized (zeroed above, then we
    // mutated 4 bits).
    let rc = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &termios) };
    if rc != 0 {
        return Err(format!("tcsetattr failed: rc={rc}"));
    }
    Ok(())
}

/// No-op fallback for non-Unix targets. Windows ConPTY doesn't expose
/// line-discipline echoes in the same way, and the Tauri app is
/// macOS-only anyway. Returns `Err` so call sites can log it
/// consistently — see the `#[cfg(unix)]` doc above for the
/// best-effort rationale.
#[cfg(not(unix))]
pub fn configure_pty_no_echo(_master: &dyn MasterPty) -> Result<(), String> {
    Err("configure_pty_no_echo is unix-only".to_string())
}

// ─── Tests ────────────────────────────────────────────────────────────────
//
// Originally in `src-tauri/src/pty.rs::tests::configure_pty_command_*`
// alongside the rest of the pty.rs test suite. Moved here with the
// function it covers in Task 4 of the kaya-cli refactor.
//
// All env-mutating tests are serialized through `ENV_LOCK` because
// `std::env::set_var` / `remove_var` are documented as not safe to
// call concurrently with each other or with reads. Without the lock
// the `*_injects_*` tests (which set a value) race with the
// `*_falls_back_to_*` tests (which remove it) — the second thread to
// touch the env wins, and the "remove" path reads the value the
// "set" path just put down. Cargo runs tests in parallel by default.
//
// Windows 移植 Phase 2(2026-08-24):整个测试模块 unix-only —— TERM/
// locale 用例 spawn `/bin/zsh`、no_echo 用例走 nix termios,两者都是
// unix 前提;且被测的 TERM/LC_* 注入在 Windows 上已被 cfg(unix) 跳过,
// 跑了也是空转。

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    use std::io::Read;
    use std::time::{Duration, Instant};

    // Serialize tests that mutate process env vars (LC_ALL, LANG,
    // TERM). Uses the SHARED `pty::env::ENV_LOCK` (Round-70), not a
    // private copy: these tests spawn `zsh` (a PATH lookup), and
    // `pty::env::tests::probe_env_handles_missing_sw_vers` sets
    // PATH="" under that shared lock — a private lock here let the
    // two race, and the spawn failed with ENOENT ("spawn zsh: No
    // such file or directory") whenever the scheduler overlapped
    // them.
    use crate::pty::env::ENV_LOCK;

    // Round-132 v2: hold the spawn lock through the entire read of
    // the child's stdout buffer (not just the spawn call). On macOS
    // Apple Silicon, `pair.master.try_clone_reader()` (which goes
    // through kqueue) races with the just-forked child's `setsid` /
    // `sigprocmask` pre-exec callbacks under high thread contention,
    // producing the "spawn zsh: No such file or directory (os error
    // 2)" panic unpredictably. The lock-hold-time overhead is
    // ~3–10ms per PTY test (most of the lock window is real test
    // work, not mutex overhead), well under cargo's per-test budget.
    // See `crate::pty::SHELL_SPAWN_LOCK` doc-comment.
    use crate::pty::SHELL_SPAWN_LOCK;

    // —— configure_pty_command TERM env ——
    //
    // Regression: in the packaged `.dmg`, the parent process (launchd /
    // Finder double-click) has no controlling terminal, so the parent
    // process's `TERM` is unset. If `configure_pty_command` doesn't
    // inject `TERM` explicitly, the spawned `zsh -l` also has no `TERM`
    // and zle refuses to interpret arrow keys / delete (escape
    // sequences zle needs a termcap entry to decode). All three tests
    // below spawn a real PTY and read what the shell actually sees.

    /// Spawn `zsh -f -c "printf 'TERM=[%s]\n' \"$TERM\""` in a real PTY
    /// with `configure_pty_command` applied, drain the reader until the
    /// "TERM" marker lands, and return the accumulated output. Uses a
    /// bracketed `printf` format so an unset / empty TERM renders as
    /// `TERM=[]` — distinct from any real value like `TERM=[xterm-256color]`.
    fn spawn_zsh_and_read_term() -> String {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");

        let mut cmd = CommandBuilder::new("/bin/zsh");
        // -f: no rc noise (consistent with the LLM run_shell tool).
        // -c <expr>: run a single expression, then exit.
        cmd.arg("-f");
        cmd.arg("-c");
        cmd.arg("printf 'TERM=[%s]\\n' \"$TERM\"");
        configure_pty_command(&mut cmd, None);

        let _pty_lock = SHELL_SPAWN_LOCK.lock();
        let mut child = pair.slave.spawn_command(cmd).expect("spawn zsh");
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader().expect("clone reader");
        let mut buf = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let mut tmp = [0u8; 256];
            match reader.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|w| w == b"TERM") {
                        // Drain a bit more in case the closing ']' is
                        // still in flight.
                        std::thread::sleep(Duration::from_millis(50));
                        let mut extra = [0u8; 256];
                        if let Ok(m) = reader.read(&mut extra) {
                            if m > 0 {
                                buf.extend_from_slice(&extra[..m]);
                            }
                        }
                        break;
                    }
                }
                Err(_) => break,
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        let _ = child.wait();
        String::from_utf8_lossy(&buf).into_owned()
    }

    /// RAII guard that restores an arbitrary list of env vars on drop
    /// — guarantees restoration even if the test panics mid-flight
    /// (e.g. a failed `assert!`), so subsequent tests in the same
    /// process see a clean environment.
    ///
    /// Used by both the TERM tests and the locale tests below: pass
    /// any number of `(name, value_to_set)` pairs, where `value=None`
    /// means `remove_var`. Drop restores each name to its prior value
    /// (or removes it if it was unset).
    struct EnvGuard {
        saved: Vec<(&'static str, Option<String>)>,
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
            Self { saved }
        }
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (name, saved) in &self.saved {
                match saved.as_deref() {
                    Some(v) => std::env::set_var(name, v),
                    None => std::env::remove_var(name),
                }
            }
        }
    }

    /// The helper must inject a non-empty `TERM` even when the parent
    /// process already has one set (e.g. dev mode launches from a real
    /// terminal with `xterm-256color`). This locks the production-path
    /// happy case.
    #[test]
    fn configure_pty_command_injects_term_env() {
        let _lock = ENV_LOCK.lock();
        let out = spawn_zsh_and_read_term();
        assert!(
            out.contains("TERM=["),
            "expected shell to print TERM=[...]; got: {out:?}"
        );
        // Bracketed form: an empty TERM would print "TERM=[]", which is
        // the exact bug regression. Fail loudly.
        assert!(
            !out.contains("TERM=[]"),
            "TERM must be non-empty (bug regression: packaged .dmg left TERM unset, \
             zle then can't interpret arrow keys / delete); got: {out:?}"
        );
    }

    /// When the parent process has no `TERM` set (the packaged .dmg
    /// case), `configure_pty_command` must fall back to a sensible
    /// default rather than emitting the empty string. `EnvGuard`
    /// restores the original value (or absence) on every exit path.
    #[test]
    fn configure_pty_command_term_falls_back_to_xterm_256color() {
        let _lock = ENV_LOCK.lock();
        let _guard = EnvGuard::set(&[("TERM", None)]);
        let out = spawn_zsh_and_read_term();
        assert!(
            out.contains("TERM=[xterm-256color]"),
            "expected TERM to fall back to xterm-256color when parent has none; got: {out:?}"
        );
    }

    /// Some headless / CI environments export `TERM=""` (empty string,
    /// not unset). `std::env::var` returns `Ok("")` in that case, so a
    /// naive `unwrap_or_else` would pass the empty string through to
    /// zsh and zle would still fail. The helper must treat empty
    /// the same as unset.
    #[test]
    fn configure_pty_command_term_empty_string_falls_back_to_xterm_256color() {
        let _lock = ENV_LOCK.lock();
        let _guard = EnvGuard::set(&[("TERM", Some(""))]);
        let out = spawn_zsh_and_read_term();
        assert!(
            out.contains("TERM=[xterm-256color]"),
            "expected empty TERM to fall back to xterm-256color (not pass through as empty); \
             got: {out:?}"
        );
        assert!(
            !out.contains("TERM=[]"),
            "empty parent TERM must not be passed through; got: {out:?}"
        );
    }

    // —— configure_pty_command locale env ——
    //
    // Regression: in the packaged `.dmg`, the parent process (launchd /
    // Finder double-click) has no LANG / LC_ALL — those env vars are
    // only set by a controlling terminal. Without explicit injection,
    // the child zsh runs in C/POSIX locale, where `stty`'s default
    // output post-processing renders every high byte (0x80-0xFF) as a
    // `@^X` control-char glyph. Result: `cat ~/.ssh/config` (or any
    // file with Chinese comments) prints as garbled escape-style
    // output (`# @^0 60 @^R@^0^Q@^A@^次]活 L^E`) instead of the actual
    // UTF-8 characters. Fix: inject LC_ALL / LANG / LC_CTYPE
    // explicitly, inheriting from the parent when present and
    // falling back to en_US.UTF-8 (universally present on every
    // macOS system). All three tests spawn a real PTY and read what
    // the shell actually sees — mirrors the TERM-env test pattern.

    /// Spawn `zsh -f -c "printf 'LC_ALL=[%s] LANG=[%s] LC_CTYPE=[%s]\n' ..."`
    /// in a real PTY with `configure_pty_command` applied, drain the
    /// reader until the "LC_ALL" marker lands, and return the
    /// accumulated output. Bracketed `printf` format so unset / empty
    /// locale vars render as `LC_ALL=[]` — distinct from any real
    /// value like `LC_ALL=[en_US.UTF-8]`.
    fn spawn_zsh_and_read_locale() -> String {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");

        let mut cmd = CommandBuilder::new("/bin/zsh");
        // -f: no rc noise (consistent with the LLM run_shell tool).
        // -c <expr>: run a single expression, then exit.
        cmd.arg("-f");
        cmd.arg("-c");
        cmd.arg(
            "printf 'LC_ALL=[%s] LANG=[%s] LC_CTYPE=[%s]\\n' \"$LC_ALL\" \"$LANG\" \"$LC_CTYPE\"",
        );
        configure_pty_command(&mut cmd, None);

        let _pty_lock = SHELL_SPAWN_LOCK.lock();
        let mut child = pair.slave.spawn_command(cmd).expect("spawn zsh");
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader().expect("clone reader");
        let mut buf = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let mut tmp = [0u8; 256];
            match reader.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(6).any(|w| w == b"LC_ALL") {
                        // Drain a bit more in case the closing ']' is
                        // still in flight.
                        std::thread::sleep(Duration::from_millis(50));
                        let mut extra = [0u8; 256];
                        if let Ok(m) = reader.read(&mut extra) {
                            if m > 0 {
                                buf.extend_from_slice(&extra[..m]);
                            }
                        }
                        break;
                    }
                }
                Err(_) => break,
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        let _ = child.wait();
        String::from_utf8_lossy(&buf).into_owned()
    }

    /// Happy path: parent has LC_ALL / LANG set (dev mode launches
    /// from a real terminal — the shell exports these to the
    /// controlling terminal's locale). The child zsh should see the
    /// parent's value, and LC_CTYPE should be set to match.
    #[test]
    fn configure_pty_command_injects_locale_env() {
        let _lock = ENV_LOCK.lock();
        let _guard = EnvGuard::set(&[
            ("LC_ALL", Some("zh_CN.UTF-8")),
            ("LANG", Some("zh_CN.UTF-8")),
        ]);
        let out = spawn_zsh_and_read_locale();
        assert!(
            out.contains("LC_ALL=[zh_CN.UTF-8]"),
            "expected LC_ALL to inherit from parent; got: {out:?}"
        );
        assert!(
            out.contains("LANG=[zh_CN.UTF-8]"),
            "expected LANG to inherit from parent; got: {out:?}"
        );
        assert!(
            out.contains("LC_CTYPE=[zh_CN.UTF-8]"),
            "expected LC_CTYPE to be set; got: {out:?}"
        );
    }

    /// Packaged .dmg scenario: the parent process (launchd / Finder
    /// double-click) has no LANG / LC_ALL set. The child zsh must
    /// still see a UTF-8 locale — fall back to en_US.UTF-8 (present
    /// on every macOS system) so the user gets working UTF-8 output
    /// even when the .app is double-clicked from Finder.
    #[test]
    fn configure_pty_command_locale_falls_back_to_en_us_utf8() {
        let _lock = ENV_LOCK.lock();
        let _guard = EnvGuard::set(&[("LC_ALL", None), ("LANG", None)]);
        let out = spawn_zsh_and_read_locale();
        assert!(
            out.contains("LC_ALL=[en_US.UTF-8]"),
            "expected LC_ALL to fall back to en_US.UTF-8; got: {out:?}"
        );
        assert!(
            out.contains("LANG=[en_US.UTF-8]"),
            "expected LANG to fall back to en_US.UTF-8; got: {out:?}"
        );
        assert!(
            out.contains("LC_CTYPE=[en_US.UTF-8]"),
            "expected LC_CTYPE to fall back to en_US.UTF-8; got: {out:?}"
        );
        assert!(
            !out.contains("LC_ALL=[]"),
            "empty / unset parent locale must not be passed through; got: {out:?}"
        );
    }

    /// Some headless / CI environments export `LC_ALL=""` (empty
    /// string, not unset). `std::env::var` returns `Ok("")` in that
    /// case, so a naive `unwrap_or_else` would pass the empty string
    /// through to zsh — which would then run in the empty locale
    /// (== C) and re-render UTF-8 as @^X control-char glyphs. The
    /// helper must treat empty the same as unset.
    #[test]
    fn configure_pty_command_locale_empty_string_falls_back_to_en_us_utf8() {
        let _lock = ENV_LOCK.lock();
        let _guard = EnvGuard::set(&[("LC_ALL", Some("")), ("LANG", Some(""))]);
        let out = spawn_zsh_and_read_locale();
        assert!(
            !out.contains("LC_ALL=[]"),
            "empty parent LC_ALL must not be passed through; got: {out:?}"
        );
        assert!(
            !out.contains("LANG=[]"),
            "empty parent LANG must not be passed through; got: {out:?}"
        );
        assert!(
            out.contains("LC_ALL=[en_US.UTF-8]"),
            "empty LC_ALL must fall back to en_US.UTF-8; got: {out:?}"
        );
        assert!(
            out.contains("LC_CTYPE=[en_US.UTF-8]"),
            "empty LC_ALL must cause LC_CTYPE to fall back to en_US.UTF-8; got: {out:?}"
        );
    }

    /// LC_ALL wins over LANG — POSIX precedence. We set the resolved
    /// locale into all three vars (LC_ALL / LANG / LC_CTYPE) using the
    /// value derived from LC_ALL > LANG, so the child must see the
    /// LC_ALL-derived value even if the parent's LANG differs.
    ///
    /// This test guards the `or_else` chain in `configure_pty_command`:
    /// reordering it would still pass the existing "both equal" test
    /// (above) but break this one. If a future change starts honoring
    /// LANG over LC_ALL, this test fails loudly.
    #[test]
    fn configure_pty_command_locale_lc_all_takes_precedence_over_lang() {
        let _lock = ENV_LOCK.lock();
        let _guard = EnvGuard::set(&[
            ("LC_ALL", Some("zh_CN.UTF-8")),
            ("LANG", Some("en_US.UTF-8")),
        ]);
        let out = spawn_zsh_and_read_locale();
        assert!(
            out.contains("LC_ALL=[zh_CN.UTF-8]"),
            "LC_ALL should win over LANG; got: {out:?}"
        );
        assert!(
            out.contains("LANG=[zh_CN.UTF-8]"),
            "LANG should mirror the resolved locale (LC_ALL-derived); got: {out:?}"
        );
        assert!(
            out.contains("LC_CTYPE=[zh_CN.UTF-8]"),
            "LC_CTYPE should follow the resolved locale; got: {out:?}"
        );
        assert!(
            !out.contains("LANG=[en_US.UTF-8]"),
            "parent LANG=en_US.UTF-8 must NOT leak through when LC_ALL is set; got: {out:?}"
        );
    }

    // —— configure_pty_no_echo (round-80, 2026-07-07) ——
    //
    // User-reported: "创建新窗口的时候,打这些乱七八糟的干嘛?".
    // terminalTabs.ts::createTab raw-writes `cd "<path>"` and
    // `preexec() {...}; precmd() {...}` to the new PTY during tab
    // creation. With kernel-default `ECHO` on, the line discipline
    // echoes each input byte back through master-read → xterm as
    // visible source-code noise. The fix is to call
    // `configure_pty_no_echo` on the master fd BEFORE zsh spawns so
    // those bytes never reach the echo path. The frontend-visible bug
    // happens at the kernel line-discipline layer, which vitest / the
    // React layer can't simulate — so we test the kernel state
    // directly via portable-pty's `get_termios()` accessor.
    //
    // Strategy: open a real PTY, snapshot `c_lflag` BEFORE, call
    // `configure_pty_no_echo`, snapshot AFTER, assert all four echo
    // bits (ECHO / ECHOE / ECHOK / ECHONL) flipped from set to clear.
    // The "preserved-bits" assertion (ISIG / ICANON still on) is the
    // regression guard against accidentally clearing flags zsh's
    // line editor relies on.

    /// Open a real PTY and return the master. Tests below consume it
    /// or drop it explicitly. We deliberately DON'T spawn any child
    /// — the kernel line-discipline ECHO state we're testing lives on
    /// the master/slave fd pair and is independent of any process.
    ///
    /// unix-only(Windows 移植 Phase 0, 2026-08-24):仅服务下方 4 个
    /// nix termios 契约测试,随之一并 cfg(unix)。
    #[cfg(unix)]
    fn open_pty() -> Box<dyn MasterPty + Send> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");
        pair.master
    }

    /// Round-80 main test: after `configure_pty_no_echo`, the four
    /// echo-related LFLAG bits (ECHO / ECHOE / ECHOK / ECHONL) MUST be
    /// cleared. This is the kernel-state half of the round-80 contract
    /// — it directly proves that master-write bytes no longer flow back
    /// through line-discipline echo into master-read → xterm.
    ///
    /// unix-only(Windows 移植 Phase 0, 2026-08-24):nix termios 是
    /// unix-only dev-dep;Windows ConPTY 无 line-discipline ECHO。
    #[cfg(unix)]
    #[test]
    fn configure_pty_no_echo_clears_echo_lflag_bits() {
        use nix::sys::termios::LocalFlags;

        let master = open_pty();

        // Sanity: kernel default IS to leave ECHO on. If a CI runner
        // pre-cleared it (rare), the bug doesn't apply — record and
        // skip rather than fail misleadingly.
        let before = master.get_termios().expect("get_termios before");
        if !before.local_flags.contains(LocalFlags::ECHO) {
            eprintln!("[round-80] skipping: kernel-default ECHO is already off on this platform");
            return;
        }

        configure_pty_no_echo(&*master).expect("configure_pty_no_echo");

        let after = master.get_termios().expect("get_termios after");
        let lflag = after.local_flags;
        assert!(
            !lflag.contains(LocalFlags::ECHO),
            "ECHO bit must be cleared; got local_flags={lflag:?}"
        );
        assert!(
            !lflag.contains(LocalFlags::ECHOE),
            "ECHOE bit must be cleared; got local_flags={lflag:?}"
        );
        assert!(
            !lflag.contains(LocalFlags::ECHOK),
            "ECHOK bit must be cleared; got local_flags={lflag:?}"
        );
        assert!(
            !lflag.contains(LocalFlags::ECHONL),
            "ECHONL bit must be cleared; got local_flags={lflag:?}"
        );

        // Regression guard: zsh's line editor needs ISIG (signal
        // generation on Ctrl-C) and ICANON (canonical-mode line
        // editing). If a future refactor masks `!LFLAG_BITS`
        // carelessly, those would silently flip OFF and kill
        // interactive line editing — the user would see an unreadable
        // prompt.
        assert!(
            lflag.contains(LocalFlags::ISIG),
            "ISIG must remain set for Ctrl-C signal delivery; got local_flags={lflag:?}"
        );
        assert!(
            lflag.contains(LocalFlags::ICANON),
            "ICANON must remain set for zsh's canonical-mode line editor; got local_flags={lflag:?}"
        );
    }

    /// Round-80 control: BEFORE `configure_pty_no_echo`, the ECHO bit
    /// is set on a kernel-default PTY. Without this control the main
    /// test could pass spuriously (e.g. if `get_termios` started
    /// returning zeros) — proving the precondition keeps the
    /// suppression test honest.
    ///
    /// unix-only(Windows 移植 Phase 0, 2026-08-24):同上。
    #[cfg(unix)]
    #[test]
    fn configure_pty_no_echo_precondition_default_echo_set() {
        use nix::sys::termios::LocalFlags;

        let master = open_pty();
        let termios = master.get_termios().expect("get_termios");
        assert!(
            termios.local_flags.contains(LocalFlags::ECHO),
            "precondition: kernel-default PTY must have ECHO on \
             (round-80 only matters on ECHO-on platforms); \
             got local_flags={:?}",
            termios.local_flags
        );
    }

    /// Round-80 end-to-end contract: after `configure_pty_no_echo`,
    /// bytes written to the PTY master must NOT be echoed back through
    /// master-read. The earlier c_lflag-bit test only proves we
    /// toggled the right kernel flag — it doesn't prove the flag
    /// ACTUALLY suppresses the echo path. This is the test the
    /// original round-80 was missing (the "test didn't close the
    /// door" the user pointed out in the second critique).
    ///
    /// Mechanism: spawn `cat` in the slave (cat reads stdin, writes
    /// to stdout, so master-read sees ECHO'd input + cat's stdout
    /// copy of the same bytes). With ECHO off, master-read should
    /// see exactly the bytes cat produced — NOT a doubled stream.
    /// We send a known marker, then count how many times it appears
    /// in the accumulated output: ECHO on → 2 (or more); ECHO off →
    /// exactly 1 (the cat echo of stdin to stdout).
    /// unix-only(Windows 移植 Phase 0, 2026-08-24):nix termios 与
    /// `/bin/cat` 都是 unix 前提。
    #[cfg(unix)]
    #[test]
    fn configure_pty_no_echo_does_not_echo_written_bytes_through_master_read() {
        use std::io::Write;
        use std::time::Duration;

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");

        // Sanity: only meaningful if ECHO is on by default on this
        // platform. If kernel already has ECHO off, the bug doesn't
        // apply and the assertion would be vacuous.
        use nix::sys::termios::LocalFlags;
        let initial = pair.master.get_termios().expect("get_termios");
        if !initial.local_flags.contains(LocalFlags::ECHO) {
            eprintln!("[round-80] skipping: kernel-default ECHO is already off on this platform");
            return;
        }

        // Production order: configure ECHO off BEFORE spawn (so zsh /
        // cat inherits the no-echo tty).
        configure_pty_no_echo(&*pair.master).expect("configure_pty_no_echo");

        let cmd = CommandBuilder::new("/bin/cat");
        // `cat` with no args reads stdin, writes stdout. Reading its
        // own stdin would echo on the tty; with ECHO off, the
        // line-discipline path is silent and we only see the
        // stdin→stdout copy cat produces.
        let _pty_lock = SHELL_SPAWN_LOCK.lock();
        let child = pair.slave.spawn_command(cmd).expect("spawn cat");
        drop(pair.slave);
        // Round-132: release the spawn lock immediately after

        let reader = pair.master.try_clone_reader().expect("clone reader");
        let mut writer = pair.master.take_writer().expect("take writer");

        // Unique marker that won't collide with `cat`'s normal output.
        // The marker is 12 hex chars (NO trailing \n) so it can't be
        // miscounted by ONLCR (\n → \r\n) translation. The match
        // count is by 12-byte windows, not 13-byte windows. The
        // trailing \n we DO add is for the line-discipline / cat
        // flush behavior.
        let marker = b"MKR90081AB77";
        let marker_with_lf = b"MKR90081AB77\n";

        // Drain the prompt / early cat banner (cat has none in -f mode
        // but the tty driver may emit one). Wait for cat to be
        // running before writing — if we write to master before cat
        // exec'd, the bytes are buffered at the tty driver level and
        // may be lost when master is dropped. 200ms is generous
        // (cat execs in <50ms on macOS).
        std::thread::sleep(Duration::from_millis(200));
        writer.write_all(marker_with_lf).expect("write marker");
        writer.flush().expect("flush marker");

        // Spawn the read thread first so it's already blocked in
        // `read()` waiting for tty output. The thread sends the
        // first read's bytes on the channel as soon as they
        // arrive, then sends the second read's bytes (if any) and
        // exits. The main thread reads from the channel with a
        // generous timeout to collect both.
        //
        // We send a fresh Vec<u8> on the channel per read so the
        // main thread can tell "first read" from "second read"
        // (the ECHO-on echo path is the 2nd copy of the marker,
        // landing in the 2nd read's buffer).
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let reader_thread = std::thread::spawn(move || {
            let mut r = reader;
            let mut tmp = [0u8; 256];
            // First read: cat's stdin→stdout copy. Send as soon as
            // we have bytes (or EOF / error). Don't wait for the
            // second read — the main thread is waiting on us.
            match r.read(&mut tmp) {
                Ok(0) | Err(_) => {
                    let _ = tx.send(Vec::new());
                }
                Ok(n) => {
                    let _ = tx.send(tmp[..n].to_vec());
                }
            }
            // Second read: catch any in-flight ECHO echo (ECHO on
            // case). If it blocks, the test scope will drop the
            // PTY master, sending EOF to cat, and the read will
            // return Ok(0).
            match r.read(&mut tmp) {
                Ok(0) | Err(_) => {}
                Ok(n) => {
                    let _ = tx.send(tmp[..n].to_vec());
                }
            }
        });

        // Drop writer to close the master, which sends EOF to
        // cat's slave stdin so it exits. (Reader is owned by the
        // thread; thread will exit when master is dropped at test
        // scope end, sending EOF to cat's slave — and then the
        // thread's 2nd read returns Ok(0).)
        drop(writer);

        let first = rx.recv_timeout(Duration::from_secs(3)).unwrap_or_default();
        let second = rx
            .recv_timeout(Duration::from_millis(500))
            .unwrap_or_default();
        let _ = reader_thread;
        drop(child);

        // Concatenate both reads' bytes for the count assertion.
        let mut buf = first;
        buf.extend_from_slice(&second);

        // Count occurrences of the marker in the accumulated output.
        // ECHO on (the bug) would give us >= 2 (line-discipline echo
        // + cat's stdin→stdout copy). ECHO off (the fix) gives us
        // exactly 1.
        let count: usize = buf.windows(marker.len()).filter(|w| *w == marker).count();

        let out = String::from_utf8_lossy(&buf);
        assert!(
            count == 1,
            "round-80 contract: ECHO-off means master-read sees cat's \
             stdin→stdout copy exactly once, NOT twice (the second \
             copy would be the line-discipline ECHO path). \
             Got count={count} (expected 1). Output: {out:?}"
        );
    }

    /// Round-80 control: WITHOUT `configure_pty_no_echo`, the
    /// kernel-default PTY echoes written bytes through master-read
    /// (the bug). This is the negative control — without it, the
    /// end-to-end test above could pass spuriously if `cat` stopped
    /// echoing for some other reason.
    /// unix-only(Windows 移植 Phase 0, 2026-08-24):同上。
    #[cfg(unix)]
    #[test]
    fn pty_with_default_echo_does_echo_written_bytes_through_master_read() {
        use std::io::Write;
        use std::time::Duration;

        use nix::sys::termios::LocalFlags;
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");

        // Skip if ECHO isn't on by default — the negative control
        // only proves the bug exists in this baseline.
        let initial = pair.master.get_termios().expect("get_termios");
        if !initial.local_flags.contains(LocalFlags::ECHO) {
            eprintln!("[round-80] skipping: kernel-default ECHO is already off on this platform");
            return;
        }

        // NOTE: deliberately do NOT call configure_pty_no_echo here.
        let cmd = CommandBuilder::new("/bin/cat");
        let _pty_lock = SHELL_SPAWN_LOCK.lock();
        let child = pair.slave.spawn_command(cmd).expect("spawn cat");
        drop(pair.slave);

        let reader = pair.master.try_clone_reader().expect("clone reader");
        let mut writer = pair.master.take_writer().expect("take writer");

        let marker = b"MKR90081AB77";
        let marker_with_lf = b"MKR90081AB77\n";
        // Wait for cat to exec before writing (see positive test
        // comment for the rationale).
        std::thread::sleep(Duration::from_millis(200));
        writer.write_all(marker_with_lf).expect("write marker");
        writer.flush().expect("flush marker");

        // Same drain pattern as the positive test (see comment
        // there). We expect count >= 2 here because the
        // line-discipline echo path produces a 2nd copy of the
        // marker bytes within microseconds of the first.
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let reader_thread = std::thread::spawn(move || {
            let mut r = reader;
            let mut tmp = [0u8; 256];
            match r.read(&mut tmp) {
                Ok(0) | Err(_) => {
                    let _ = tx.send(Vec::new());
                }
                Ok(n) => {
                    let _ = tx.send(tmp[..n].to_vec());
                }
            }
            match r.read(&mut tmp) {
                Ok(0) | Err(_) => {}
                Ok(n) => {
                    let _ = tx.send(tmp[..n].to_vec());
                }
            }
        });

        drop(writer);

        let first = rx.recv_timeout(Duration::from_secs(3)).unwrap_or_default();
        let second = rx
            .recv_timeout(Duration::from_millis(500))
            .unwrap_or_default();
        let _ = reader_thread;
        drop(child);

        let mut buf = first;
        buf.extend_from_slice(&second);

        let count: usize = buf.windows(marker.len()).filter(|w| *w == marker).count();
        let out = String::from_utf8_lossy(&buf);
        assert!(
            count >= 2,
            "negative control: WITHOUT configure_pty_no_echo, the \
             kernel-default ECHO must produce >=2 copies of the \
             marker (line-discipline echo + cat's stdin→stdout). \
             Got count={count}. Output: {out:?}"
        );
    }
}
