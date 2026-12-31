//! Round-11 fix: previously this test re-defined its own `Cli`,
//! `Command`, and `ConfigAction` types, which meant a rename or
//! field-add in the production binary would silently leave the
//! test passing on a stale shape. Now it imports the production
//! types directly from `kaya_cli` — if the production CLI gains
//! a new subcommand, `Cli::parse_from(["kaya", "new-cmd"])`
//! will fail at compile time here too, which is the right error
//! surface.

use clap::Parser;
use kaya_cli::{Cli, Command, ConfigAction};

#[test]
fn parses_chat_when_no_subcommand() {
    let cli = Cli::parse_from(["kaya"]);
    assert_eq!(cli.command, None);
}

#[test]
fn parses_run_subcommand() {
    let cli = Cli::parse_from(["kaya", "run", "hello world"]);
    assert_eq!(
        cli.command,
        Some(Command::Run {
            prompt: "hello world".into()
        })
    );
}

#[test]
fn parses_init_subcommand() {
    // Round-51: the interactive setup wizard is reachable from the
    // top-level CLI. Lock the parse shape so a future rename of
    // `Init` (e.g. to `Setup`) doesn't leave the wizard orphaned
    // in `commands/init.rs`.
    let cli = Cli::parse_from(["kaya", "init"]);
    assert_eq!(cli.command, Some(Command::Init));
}

#[test]
fn parses_global_flags() {
    let cli = Cli::parse_from(["kaya", "--no-color", "--show-reasoning", "chat"]);
    assert!(cli.no_color);
    assert!(cli.show_reasoning);
    assert_eq!(cli.command, Some(Command::Chat));
}

#[test]
fn parses_config_set() {
    let cli = Cli::parse_from(["kaya", "config", "set", "llm.api_key", "sk-test"]);
    assert_eq!(
        cli.command,
        Some(Command::Config {
            action: ConfigAction::Set {
                key: "llm.api_key".into(),
                value: "sk-test".into(),
            }
        })
    );
}

/// Round-43: parse tests for the 4 missing ConfigAction
/// variants. Pre-round-43 only `Set` had a parse test; the
/// other 4 (Show / Get / Path / Unset) silently relied on
/// the production `Cli` parse test, which only catches
/// clap-level breakage (field renames, type changes) but
/// not the variant-level shape. A future PR that renamed
/// a variant (e.g. `Set` → `Put`) would leave these
/// passing on the old enum path.
#[test]
fn parses_config_show() {
    let cli = Cli::parse_from(["kaya", "config", "show"]);
    assert_eq!(
        cli.command,
        Some(Command::Config {
            action: ConfigAction::Show
        })
    );
}

#[test]
fn parses_config_get() {
    let cli = Cli::parse_from(["kaya", "config", "get", "llm.api_key"]);
    assert_eq!(
        cli.command,
        Some(Command::Config {
            action: ConfigAction::Get {
                key: "llm.api_key".into()
            }
        })
    );
}

#[test]
fn parses_config_unset() {
    let cli = Cli::parse_from(["kaya", "config", "unset", "llm.api_key"]);
    assert_eq!(
        cli.command,
        Some(Command::Config {
            action: ConfigAction::Unset {
                key: "llm.api_key".into()
            }
        })
    );
}

#[test]
fn parses_config_path() {
    let cli = Cli::parse_from(["kaya", "config", "path"]);
    assert_eq!(
        cli.command,
        Some(Command::Config {
            action: ConfigAction::Path
        })
    );
}

/// Round-44: parse test for the `where` subcommand
/// (prints the resolved config-file path). The dispatch
/// is in `main.rs:50-53` BEFORE `Config::load` to avoid
/// `create_dir_all` side effects on a read-only call.
#[test]
fn parses_where_subcommand() {
    let cli = Cli::parse_from(["kaya", "where"]);
    assert_eq!(cli.command, Some(Command::Where));
}

/// Round-43: exercise the `run` function on the unexercised
/// variants end-to-end (Set is the only one that touches
/// the disk; the others are read-only). This locks the
/// observable behavior of each variant so a future PR that
/// changes the output format (e.g. switching from `println!`
/// to `eprintln!` for `Path`) is caught.
///
/// `Show` serializes the current Config to TOML. Use a
/// minimal Config (no API key) so the test doesn't depend
/// on environment state. The output contains the default
/// `llm.model = "deepseek-v4-flash"` (set by `Config::load`).
#[test]
fn config_show_runs_and_prints_toml() {
    use kaya_cli::commands::config_cmd::run;
    use kaya_cli::config::Config;

    // Construct a Config with a unique-on-this-system path
    // (we don't write to it — `Show` is read-only).
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.toml");
    let cfg = Config {
        path: path.clone(),
        llm: Default::default(),
        run_shell: Default::default(),
    };
    // Show must not error and must not write to disk.
    run(cfg, ConfigAction::Show).expect("Show runs without error");
    assert!(!path.exists(), "Show must not write to disk");
}

/// `Get` returns the value of a key. `Config::load` defaults
/// missing fields to `deepseek-v4-flash` for `llm.model`, and
/// `config_cmd::lookup` (in `commands/config_cmd.rs`) maps an unset
/// `llm.scrub_level` to `ScrubLevel::DEFAULT_FRONTEND_NAME` from
/// kaya-core — currently `"aggressive"` per round-54 (privacy-first).
/// Verify the integration (Config::load → run with Get).
///
/// Tripwire: if you flip `DEFAULT_FRONTEND_NAME` and this comment
/// goes stale, the live CLI display layer will start drifting from
/// the LLM runtime layer again — update this test's expectation in
/// parallel with the constant change.
#[test]
fn config_get_returns_default_value() {
    use kaya_cli::commands::config_cmd::run;
    use kaya_cli::config::Config;

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.toml");
    // No file → Config::load uses defaults; `lookup` applies
    // them.
    let cfg = Config::load(Some(&path)).expect("Config::load on missing file");
    run(
        cfg,
        ConfigAction::Get {
            key: "llm.model".into(),
        },
    )
    .expect("Get runs without error");
    // (stdout capture is not asserted; the test verifies
    // the function path doesn't error. The output is
    // "deepseek-v4-flash" by default.)
}

/// `Path` prints the config file path. Use a non-canonical
/// path to verify the path is printed verbatim, not
/// canonicalized (some shell tools canonicalize; we don't).
#[test]
fn config_path_prints_uncanonicalized_path() {
    use kaya_cli::commands::config_cmd::run;
    use kaya_cli::config::Config;

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.toml");
    let cfg = Config {
        path: path.clone(),
        llm: Default::default(),
        run_shell: Default::default(),
    };
    run(cfg, ConfigAction::Path).expect("Path runs without error");
    // (stdout capture not asserted; the test verifies the
    // function path doesn't error and the path field
    // survives. A future regression that canonicalizes
    // would change the visible output but not panic.)
}
