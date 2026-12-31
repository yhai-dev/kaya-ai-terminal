use kaya_cli::config::{Config, ConfigError};
use std::path::PathBuf;

/// Serialize the HOME-mutating tests. `std::env::set_var` /
/// `remove_var` are documented as not safe to call concurrently with
/// each other or with reads, and the default-load tests race on HOME
/// if they run in parallel — one removes HOME just as another sets it
/// to a tempdir, and the load call sees the wrong value.
///
/// CRITICAL: this `static` MUST live at module scope, NOT inside each
/// `#[test]` function body. A function-local `static` is a *separate*
/// item per function (each gets its own address), so two tests with
/// `static ENV_LOCK: ... = ...;` inside their bodies end up with TWO
/// DIFFERENT mutexes that don't actually serialize against each other.
/// That's the bug the round-5 macOS CI failure surfaced:
///
///   default_load_errors_clearly_when_home_unset ... FAILED
///   Config::load(None) must fail when HOME is unset: Config { path:
///     "/var/folders/.../T/.tmpSOGkkv/.kaya/config.toml", ... }
///
/// — the `default_load_resolves_to_home_kaya_config` test
/// interleaved its `set_var("HOME", tempdir)` between the failing
/// test's `remove_var` and `Config::load(None)`. Same pattern is used
/// correctly at module scope in
/// `crates/kaya-core/src/pty/env.rs::tests::ENV_LOCK` (line 200)
/// and `crates/kaya-core/src/llm/agent.rs::tests::DEBUG_CAPTURE_ENV_LOCK`
/// (line 1723).
static ENV_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

fn write_toml(dir: &std::path::Path, contents: &str) -> PathBuf {
    let p = dir.join("config.toml");
    std::fs::write(&p, contents).unwrap();
    p
}

#[test]
fn load_missing_file_returns_defaulted_config() {
    let tmp = tempfile::tempdir().unwrap();
    let p = write_toml(tmp.path(), "");
    let cfg = Config::load(Some(&p)).unwrap();
    // api_key defaults to None; other fields have defaults.
    assert!(cfg.llm.api_key.is_none());
    assert_eq!(cfg.llm.model.as_deref(), Some("deepseek-v4-flash"));
}

#[test]
fn load_parses_full_file() {
    let tmp = tempfile::tempdir().unwrap();
    let p = write_toml(
        tmp.path(),
        r#"
[llm]
api_key = "sk-abc"
model = "deepseek-chat"
base_url = "https://api.deepseek.com/v1"
thinking = true
scrub_level = "balanced"

[run_shell]
cwd = "~/work"
timeout_secs = 12
output_cap_bytes = 51200
shell = "/bin/zsh"
"#,
    );
    let cfg = Config::load(Some(&p)).unwrap();
    assert_eq!(cfg.llm.api_key.as_deref(), Some("sk-abc"));
    assert_eq!(cfg.llm.thinking, Some(true));
    assert_eq!(cfg.run_shell.timeout_secs, Some(12));
    assert_eq!(cfg.run_shell.cwd.as_deref(), Some("~/work"));
}

#[test]
fn load_rejects_empty_api_key() {
    let tmp = tempfile::tempdir().unwrap();
    let p = write_toml(
        tmp.path(),
        r#"
[llm]
api_key = ""
"#,
    );
    let err = Config::load(Some(&p)).unwrap_err();
    assert!(matches!(err, ConfigError::Invalid(_)));
}

#[test]
fn load_rejects_invalid_scrub_level() {
    let tmp = tempfile::tempdir().unwrap();
    let p = write_toml(
        tmp.path(),
        r#"
[llm]
scrub_level = "ultra"
"#,
    );
    let err = Config::load(Some(&p)).unwrap_err();
    assert!(matches!(err, ConfigError::Invalid(_)));
}

// Round-5 regression (2026-06-23): the validator and the parser used
// DIFFERENT legal-value sets. Validator accepted "minimal|balanced|strict"
// but the actual scrubber (`ScrubLevel::frontend_name_to_scrub_level`)
// recognizes "aggressive|balanced|strict". So:
//   - `scrub_level = "aggressive"` (most-secure) failed validation
//   - `scrub_level = "minimal"` was accepted but treated as Balanced
//     by the scrubber (the `_ => Balanced` arm)
// These tests lock the alignment.
#[test]
fn load_accepts_aggressive_scrub_level() {
    let tmp = tempfile::tempdir().unwrap();
    let p = write_toml(
        tmp.path(),
        r#"
[llm]
scrub_level = "aggressive"
"#,
    );
    let cfg = Config::load(Some(&p)).unwrap();
    assert_eq!(cfg.llm.scrub_level.as_deref(), Some("aggressive"));
}

#[test]
fn load_rejects_minimal_scrub_level() {
    // `minimal` was previously accepted by the validator but the scrubber
    // doesn't recognize it (falls into the `_ => Balanced` arm — silently
    // weaker than the user requested). After the fix the validator must
    // reject it so the user gets a clear error instead of a surprise.
    let tmp = tempfile::tempdir().unwrap();
    let p = write_toml(
        tmp.path(),
        r#"
[llm]
scrub_level = "minimal"
"#,
    );
    let err = Config::load(Some(&p)).unwrap_err();
    assert!(matches!(err, ConfigError::Invalid(_)));
}

#[test]
fn load_accepts_strict_scrub_level() {
    // Per CLAUDE.md "the naming is INVERTED": frontend "strict" is the
    // LEAST aggressive (only known provider tokens), and "aggressive"
    // is the MOST (adds PII + high-entropy). Both must be accepted.
    let tmp = tempfile::tempdir().unwrap();
    let p = write_toml(
        tmp.path(),
        r#"
[llm]
scrub_level = "strict"
"#,
    );
    let cfg = Config::load(Some(&p)).unwrap();
    assert_eq!(cfg.llm.scrub_level.as_deref(), Some("strict"));
}

#[test]
fn load_rejects_timeout_out_of_range() {
    let tmp = tempfile::tempdir().unwrap();
    let p = write_toml(
        tmp.path(),
        r#"
[run_shell]
timeout_secs = 0
"#,
    );
    let err = Config::load(Some(&p)).unwrap_err();
    assert!(matches!(err, ConfigError::Invalid(_)));
}

#[test]
fn set_writes_dotted_key() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("config.toml");
    std::fs::write(&p, "").unwrap();
    Config::set(&p, "llm.api_key", "sk-new").unwrap();
    let cfg = Config::load(Some(&p)).unwrap();
    assert_eq!(cfg.llm.api_key.as_deref(), Some("sk-new"));
}

#[test]
fn unset_removes_dotted_key() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("config.toml");
    std::fs::write(
        &p,
        r#"
[llm]
api_key = "sk-x"
model = "deepseek-chat"
"#,
    )
    .unwrap();
    Config::unset(&p, "llm.api_key").unwrap();
    let cfg = Config::load(Some(&p)).unwrap();
    assert!(cfg.llm.api_key.is_none());
    // The user-set `model = "deepseek-chat"` above MUST survive an
    // unrelated unset — that's the whole point of this regression
    // test. Pre-round-50 the assertion was `Some("deepseek-v4-flash")`
    // (matching the then-default), but the default changed and the
    // fixture still sets the user's value explicitly, so the right
    // expectation is whatever the user wrote.
    assert_eq!(cfg.llm.model.as_deref(), Some("deepseek-chat"));
}

// === Default config path (2026-06-22 unification) ===
//
// All CLI/Desktop data lives under `~/.kaya/` — audit JSONL,
// conversation history, debug capture, AND the TOML config. This test
// locks the resolved path so a future "let's go back to XDG" PR fails
// loudly instead of silently splitting the user's data across two trees
// again. (Previous behavior: `dirs_next::config_dir().join("kaya")`,
// which resolved to `~/.config/kaya/config.toml` on Linux and
// `~/Library/Application Support/kaya/config.toml` on macOS.)
//
// We don't reach into the private `default_config_path` directly — the
// public surface is `Config::load(None)` / `Config::where()` /
// `Config::set(...)` with no path arg. We exercise both: `load(None)`
// to confirm the file materializes at the expected place, and `where()`
// to confirm the `kaya where` CLI subcommand prints the same path.

#[test]
fn default_load_resolves_to_home_kaya_config() {
    // Point $HOME at a fresh tempdir so we don't pollute the test
    // runner's real `~/.kaya/`. SAFETY: tests that mutate
    // $HOME must hold `ENV_LOCK` at module scope — see its doc comment.
    let tmp = tempfile::tempdir().unwrap();
    let _guard = ENV_LOCK.lock();
    let prev_home = std::env::var_os("HOME");
    // SAFETY: env writes are racy in general; guarded by ENV_LOCK
    // above. See https://doc.rust-lang.org/std/env/fn.set_var.html#safety
    unsafe { std::env::set_var("HOME", tmp.path()) };

    let result = Config::load(None);

    // Always restore HOME, even on failure — a leaked $HOME would break
    // every subsequent test that resolves the user's home dir.
    match prev_home.clone() {
        Some(v) => unsafe { std::env::set_var("HOME", v) },
        None => unsafe { std::env::remove_var("HOME") },
    }
    drop(_guard);

    let cfg = result.expect("Config::load(None) must succeed when HOME is set");
    let resolved = cfg.path;
    let expected_suffix = std::path::Path::new(".kaya").join("config.toml");

    assert!(
        resolved.ends_with(&expected_suffix),
        "config must live under $HOME/.kaya/config.toml (got {})",
        resolved.display()
    );
    // Stronger: the parent dir name MUST be exactly `.kaya`.
    // not `kaya` (XDG) or `kaya` nested inside `Application Support`
    // (macOS convention).
    assert_eq!(
        resolved.parent().and_then(|p| p.file_name()),
        Some(std::ffi::OsStr::new(".kaya")),
        "config's parent dir must be named exactly `.kaya`.(got {})",
        resolved.display()
    );
    // default_config_path runs `create_dir_all` on the parent, so the
    // dir must exist after load — but the file itself is only written
    // by `Config::set` / `Config::unset`, so on first-ever load the
    // file need not yet exist. Lock the dir-was-created invariant
    // (and the path component) without over-asserting on the file.
    assert!(
        resolved.parent().map(|p| p.is_dir()).unwrap_or(false),
        "{} should have been auto-created by default_config_path",
        resolved.parent().unwrap().display()
    );
}

#[test]
fn default_load_errors_clearly_when_home_unset() {
    // Windows 移植 Phase 1a:HOME 缺失会 fallback %USERPROFILE%,
    // 两个都 unset 才是报错路径。
    let _guard = ENV_LOCK.lock();
    let prev_home = std::env::var_os("HOME");
    let prev_userprofile = std::env::var_os("USERPROFILE");
    unsafe { std::env::remove_var("HOME") };
    unsafe { std::env::remove_var("USERPROFILE") };

    let result = Config::load(None);

    match prev_home.clone() {
        Some(v) => unsafe { std::env::set_var("HOME", v) },
        None => unsafe { std::env::remove_var("HOME") },
    }
    if let Some(v) = prev_userprofile {
        unsafe { std::env::set_var("USERPROFILE", v) };
    }
    drop(_guard);

    let err = result.expect_err("Config::load(None) must fail when HOME is unset");
    let msg = format!("{err}");
    assert!(
        msg.contains("HOME"),
        "error message should explain the HOME requirement (got: {msg})"
    );
}

/// Regression guard: `ENV_LOCK` MUST exist as a module-scope `static`,
/// not be deleted or moved. The round-5 macOS CI failure surfaced
/// the original bug — see `ENV_LOCK`'s doc comment above for the
/// detailed analysis.
///
/// Scope of this test: it only catches **compile-time removal** of
/// the module-scope `ENV_LOCK`. If someone deletes the module-scope
/// declaration, the references below fail to compile with
/// `cannot find value 'ENV_LOCK' in this scope` and this test
/// (along with `default_load_resolves_to_home_kaya_config`
/// / `default_load_errors_clearly_when_home_unset`) stops compiling.
///
/// It does NOT catch the original bug pattern on its own: a future
/// PR could shadow `ENV_LOCK` with a function-local `static
/// ENV_LOCK: ... = ...;` inside one of the HOME-mutating tests and
/// Rust would happily accept both (function-local shadows
/// module-scope). The actual protection against that regression is
/// (a) the CI parallel-run itself, which surfaces the race as a
/// flaking test, and (b) the warning in `ENV_LOCK`'s doc comment.
///
/// The runtime pointer-equality assertions below are tautological —
/// both nested `test_a` / `test_b` resolve `ENV_LOCK` from the
/// module scope, so the addresses always match when the static
/// exists. They exist to make the test self-documenting and to
/// fail loudly if anyone replaces `ENV_LOCK` with a different
/// expression (e.g. a `Mutex::default()` call returning a fresh
/// instance per call).
#[test]
fn env_lock_is_module_scope_shared_across_tests() {
    let module_scope_addr: *const () = &ENV_LOCK as *const parking_lot::Mutex<()> as *const ();

    fn test_a() -> *const () {
        let _g = ENV_LOCK.lock();
        &ENV_LOCK as *const parking_lot::Mutex<()> as *const ()
    }
    fn test_b() -> *const () {
        let _g = ENV_LOCK.lock();
        &ENV_LOCK as *const parking_lot::Mutex<()> as *const ()
    }

    let a_addr = test_a();
    let b_addr = test_b();

    assert_eq!(
        a_addr, module_scope_addr,
        "test_a's ENV_LOCK must be the same instance as the module-scope ENV_LOCK \
         (got {a_addr:p} vs module {module_scope_addr:p}) — a non-static Mutex::new() \
         would create a fresh instance per call"
    );
    assert_eq!(
        b_addr, module_scope_addr,
        "test_b's ENV_LOCK must be the same instance as the module-scope ENV_LOCK \
         (got {b_addr:p} vs module {module_scope_addr:p}) — a non-static Mutex::new() \
         would create a fresh instance per call"
    );
    assert_eq!(
        a_addr, b_addr,
        "test_a and test_b must share the same ENV_LOCK instance"
    );
}
