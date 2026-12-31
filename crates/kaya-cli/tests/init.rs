//! End-to-end tests for `kaya init`'s interactive wizard.
//!
//! The wizard reads from stdin in production, but here we drive it via
//! `wizard_for_test` with a `Vec<String>`-backed reader so the tests
//! stay deterministic and don't depend on a real TTY. The `PromptReader`
//! trait in `commands/init.rs` is the seam — production uses
//! `StdinReader`, tests inject `VecReader`.
//!
//! Coverage focus:
//! - Each of the 6 provider presets accepts the recommended defaults
//!   via empty Enter.
//! - Ollama's "press Enter for 'ollama'" autofill works.
//! - Custom provider requires explicit model + base_url.
//! - Thinking y/N parsing: y / yes / true / 1 → true; n / no / false /
//!   0 → false; empty → `None` (skip — keep on-disk value).
//! - Scrub level 1/2/3 → aggressive/balanced/strict; empty → `None`
//!   (skip); unrecognised input re-prompts instead of forwarding a
//!   value `validate()` will reject on the next `Config::load`.
//! - Empty input on a required field → `bail!` (covers the api_key
//!   empty bail, the Custom model empty bail, the Custom base_url
//!   empty bail).
//! - Round-trip: `wizard_for_test` + `apply` + `Config::load` produces
//!   a file whose `[llm]` table matches the wizard's collected answers.
//! - Skip-preserves: a re-run where the user presses Enter on most
//!   fields leaves the pre-existing on-disk values alone (the bug
//!   round-52 fixed — pre-fix, `thinking = true` got clobbered to
//!   `false` by an empty Enter).

use std::io;

use kaya_cli::commands::init::{apply, wizard_for_test, PresetKind, PromptReader};
use kaya_cli::config::{Config, LlmConfig, RunShellConfig};

/// Canned-reader backed by a `Vec<String>`. Each `read_line` pops the
/// front of the queue; if empty, returns EOF (empty string), which the
/// wizard treats as "press Enter" — for the required-field prompts
/// this surfaces a `bail!`, for the optional prompts this surfaces the
/// "skip — keep on-disk value" path.
struct VecReader {
    lines: std::collections::VecDeque<String>,
}

impl VecReader {
    fn new(lines: &[&str]) -> Self {
        Self {
            lines: lines.iter().map(|s| s.to_string()).collect(),
        }
    }
}

impl PromptReader for VecReader {
    fn read_line(&mut self, _prompt: &str) -> io::Result<String> {
        Ok(self.lines.pop_front().unwrap_or_default())
    }
}

#[test]
fn deepseek_explicit_values_round_trip() {
    let mut r = VecReader::new(&[
        "1",               // provider: DeepSeek
        "sk-deepseek-xyz", // api_key
        "",                // model [deepseek-v4-flash]
        "",                // base_url [https://api.deepseek.com/v1]
        "deepseek-v4-r1",  // reasoning_model
        "y",               // thinking
        "1",               // scrub_level [aggressive]
    ]);
    let a = wizard_for_test(&mut r).expect("deepseek explicit values succeed");
    assert_eq!(a.api_key.as_deref(), Some("sk-deepseek-xyz"));
    assert_eq!(a.model.as_deref(), Some("deepseek-v4-flash"));
    assert_eq!(a.base_url.as_deref(), Some("https://api.deepseek.com/v1"));
    assert_eq!(a.reasoning_model.as_deref(), Some("deepseek-v4-r1"));
    assert_eq!(a.thinking, Some(true));
    assert_eq!(a.scrub_level.as_deref(), Some("aggressive"));
}

#[test]
fn openai_preset_uses_openai_defaults() {
    let mut r = VecReader::new(&[
        "8",      // provider: OpenAI
        "sk-oai", // api_key
        "",       // model [gpt-4o-mini]
        "",       // base_url [https://api.openai.com/v1]
        "",       // reasoning_model (skip → None)
        "N",      // thinking (explicit false)
        "",       // scrub_level (skip → None; was "balanced" pre-round-52)
    ]);
    let a = wizard_for_test(&mut r).expect("openai preset succeeds");
    assert_eq!(a.model.as_deref(), Some("gpt-4o-mini"));
    assert_eq!(a.base_url.as_deref(), Some("https://api.openai.com/v1"));
    assert_eq!(a.thinking, Some(false));
    // Skip-on-Enter contract: empty input → None, not "balanced".
    assert_eq!(a.scrub_level, None);
    assert_eq!(a.reasoning_model, None);
}

#[test]
fn openrouter_preset_uses_openrouter_defaults() {
    let mut r = VecReader::new(&[
        "9",     // provider: OpenRouter
        "sk-or", // api_key
        "",      // model [anthropic/claude-sonnet-4-6]
        "",      // base_url [https://openrouter.ai/api/v1]
        "",      // reasoning_model (skip)
        "",      // thinking (no)
        "3",     // scrub_level [strict]
    ]);
    let a = wizard_for_test(&mut r).expect("openrouter preset succeeds");
    assert_eq!(a.model.as_deref(), Some("anthropic/claude-sonnet-4-6"));
    assert_eq!(a.base_url.as_deref(), Some("https://openrouter.ai/api/v1"));
    assert_eq!(a.scrub_level.as_deref(), Some("strict"));
}

#[test]
fn ollama_preset_autofills_ollama_api_key() {
    // Pressing Enter on the api_key prompt when Ollama is selected
    // autofills "ollama" (rig needs a non-empty Authorization header).
    let mut r = VecReader::new(&[
        "10", // provider: Ollama
        "",   // api_key → autofill "ollama"
        "",   // model [llama3.1:8b]
        "",   // base_url [http://localhost:11434/v1]
        "",   // reasoning_model
        "",   // thinking
        "",   // scrub_level
    ]);
    let a = wizard_for_test(&mut r).expect("ollama autofill succeeds");
    assert_eq!(a.api_key.as_deref(), Some("ollama"));
    assert_eq!(a.model.as_deref(), Some("llama3.1:8b"));
    assert_eq!(a.base_url.as_deref(), Some("http://localhost:11434/v1"));
}

#[test]
fn ollama_user_can_override_api_key() {
    // If the user DOES type a key on the Ollama flow, it passes
    // through verbatim — the autofill is only the default.
    let mut r = VecReader::new(&[
        "10",       // provider: Ollama
        "my-token", // api_key (explicit)
        "", "", "", "", "",
    ]);
    let a = wizard_for_test(&mut r).expect("ollama override succeeds");
    assert_eq!(a.api_key.as_deref(), Some("my-token"));
}

#[test]
fn moonshot_preset_uses_moonshot_defaults() {
    let mut r = VecReader::new(&[
        "2", // provider: Moonshot
        "sk-moonshot",
        "", // model [kimi-k2.6]
        "", // base_url [https://api.moonshot.cn/v1]
        "",
        "",
        "",
        "",
    ]);
    let a = wizard_for_test(&mut r).expect("moonshot preset succeeds");
    assert_eq!(a.model.as_deref(), Some("kimi-k2.6"));
    assert_eq!(a.base_url.as_deref(), Some("https://api.moonshot.cn/v1"));
}

#[test]
fn glm_preset_uses_glm_defaults() {
    // 2026-09-04 新增的 5 个 preset(MiniMax/GLM/OpenCodeZen/Qwen/
    // SiliconFlow)走同一套 default 填充路径,抽 GLM 一个锁住即可。
    let mut r = VecReader::new(&[
        "3", // provider: GLM (Zhipu)
        "sk-glm", "", // model [glm-5.2]
        "", // base_url [https://open.bigmodel.cn/api/paas/v4]
        "", "", "", "",
    ]);
    let a = wizard_for_test(&mut r).expect("glm preset succeeds");
    assert_eq!(a.model.as_deref(), Some("glm-5.2"));
    assert_eq!(
        a.base_url.as_deref(),
        Some("https://open.bigmodel.cn/api/paas/v4")
    );
}

#[test]
fn custom_requires_explicit_model_and_base_url() {
    // Happy path: user provides both.
    let mut r = VecReader::new(&[
        "11",                              // provider: Custom
        "sk-custom",                       // api_key
        "my-custom-model",                 // model (no default)
        "https://my-proxy.example.com/v1", // base_url (no default)
        "",
        "",
        "",
        "",
    ]);
    let a = wizard_for_test(&mut r).expect("custom with values succeeds");
    assert_eq!(a.model.as_deref(), Some("my-custom-model"));
    assert_eq!(
        a.base_url.as_deref(),
        Some("https://my-proxy.example.com/v1")
    );
}

#[test]
fn custom_bails_when_model_empty() {
    // Pressing Enter on the model prompt with Custom selected must
    // bail — there's no default to fall back to.
    let mut r = VecReader::new(&[
        "11", // provider: Custom
        "sk-custom",
        "", // model: empty → bail
        "https://my-proxy.example.com/v1",
        "",
        "",
        "",
        "",
    ]);
    let err = wizard_for_test(&mut r).expect_err("custom model empty must bail");
    assert!(
        format!("{err}").to_lowercase().contains("model"),
        "error should mention model (got: {err})"
    );
}

#[test]
fn custom_bails_when_base_url_empty() {
    let mut r = VecReader::new(&[
        "11", // provider: Custom
        "sk-custom",
        "my-custom-model",
        "", // base_url: empty → bail
        "",
        "",
        "",
        "",
    ]);
    let err = wizard_for_test(&mut r).expect_err("custom base_url empty must bail");
    assert!(
        format!("{err}").to_lowercase().contains("base url"),
        "error should mention base url (got: {err})"
    );
}

#[test]
fn empty_api_key_bails_for_non_ollama_presets() {
    // User selects DeepSeek but leaves api_key blank → bail.
    let mut r = VecReader::new(&["1", "", "", "", "", "", ""]);
    let err = wizard_for_test(&mut r).expect_err("empty api_key must bail");
    assert!(
        format!("{err}").to_lowercase().contains("api key"),
        "error should mention api key (got: {err})"
    );
}

#[test]
fn thinking_y_variants_set_true_n_variants_set_false_empty_skips() {
    // y / yes / true / 1 → Some(true); n / no / false / 0 →
    // Some(false); empty → None (skip — keep the on-disk value).
    // The `None` row is the round-52 fix — pre-fix, an empty Enter
    // silently coerced to `Some(false)`, clobbering an existing
    // `thinking = true` in the user's config.
    for (input, expected) in &[
        ("y", Some(true)),
        ("Y", Some(true)),
        ("yes", Some(true)),
        ("YES", Some(true)),
        ("true", Some(true)),
        ("1", Some(true)),
        ("n", Some(false)),
        ("N", Some(false)),
        ("no", Some(false)),
        ("false", Some(false)),
        ("0", Some(false)),
        ("", None),
    ] {
        let mut r = VecReader::new(&["1", "sk-x", "", "", "", *input, ""]);
        let a = wizard_for_test(&mut r).expect("thinking prompt succeeds");
        assert_eq!(
            a.thinking, *expected,
            "input {:?} → expected thinking={:?}, got {:?}",
            input, expected, a.thinking
        );
    }
}

#[test]
fn thinking_unrecognised_input_reprompts() {
    // Garbage ("maybe") triggers a re-prompt. The reader is drained
    // by the first prompt, so the second read returns "" (the wizard
    // treats this as "skip"), so the test passes with `thinking =
    // None` after one re-prompt.
    let mut r = VecReader::new(&["1", "sk-x", "", "", "", "maybe", ""]);
    let a = wizard_for_test(&mut r).expect("thinking re-prompt succeeds");
    assert_eq!(a.thinking, None);
}

#[test]
fn scrub_level_1_2_3_maps_to_aggressive_balanced_strict() {
    // 1 → aggressive.
    let mut r = VecReader::new(&["1", "sk-x", "", "", "", "", "1"]);
    let a = wizard_for_test(&mut r).expect("aggressive succeeds");
    assert_eq!(a.scrub_level.as_deref(), Some("aggressive"));

    // 2 → balanced.
    let mut r = VecReader::new(&["1", "sk-x", "", "", "", "", "2"]);
    let a = wizard_for_test(&mut r).expect("balanced succeeds");
    assert_eq!(a.scrub_level.as_deref(), Some("balanced"));

    // 3 → strict.
    let mut r = VecReader::new(&["1", "sk-x", "", "", "", "", "3"]);
    let a = wizard_for_test(&mut r).expect("strict succeeds");
    assert_eq!(a.scrub_level.as_deref(), Some("strict"));

    // Default (Enter) → None (skip — keep on-disk value).
    let mut r = VecReader::new(&["1", "sk-x", "", "", "", "", ""]);
    let a = wizard_for_test(&mut r).expect("default skip succeeds");
    assert_eq!(a.scrub_level, None);
}

#[test]
fn scrub_level_unrecognised_input_reprompts() {
    // Free-text "minimal" (a value `validate()` would reject) used to
    // pass through unchanged pre-round-52, silently writing a value
    // the next `Config::load` would refuse. Now: re-prompt. The
    // reader is drained by the first prompt, so the re-prompt sees
    // "" → break None.
    let mut r = VecReader::new(&["1", "sk-x", "", "", "", "", "minimal", ""]);
    let a = wizard_for_test(&mut r).expect("scrub re-prompt succeeds");
    assert_eq!(a.scrub_level, None);
}

#[test]
fn invalid_provider_choice_reprompts_until_valid() {
    // First two entries are garbage, third is valid (1=DeepSeek).
    let mut r = VecReader::new(&[
        "0",   // out of range
        "99",  // out of range
        "foo", // not a number
        "1",   // DeepSeek — accept
        "sk-x", "", "", "", "", "",
    ]);
    let a = wizard_for_test(&mut r).expect("re-prompt loop resolves");
    assert_eq!(a.api_key.as_deref(), Some("sk-x"));
    assert_eq!(a.model.as_deref(), Some("deepseek-v4-flash"));
}

#[test]
fn preset_kind_from_menu_parses_all_presets() {
    use PresetKind::*;
    assert_eq!(PresetKind::from_menu("1"), Some(DeepSeek));
    assert_eq!(PresetKind::from_menu("2"), Some(Moonshot));
    assert_eq!(PresetKind::from_menu("3"), Some(Glm));
    assert_eq!(PresetKind::from_menu("4"), Some(MiniMax));
    assert_eq!(PresetKind::from_menu("5"), Some(Qwen));
    assert_eq!(PresetKind::from_menu("6"), Some(SiliconFlow));
    assert_eq!(PresetKind::from_menu("7"), Some(OpenCodeZen));
    assert_eq!(PresetKind::from_menu("8"), Some(OpenAI));
    assert_eq!(PresetKind::from_menu("9"), Some(OpenRouter));
    assert_eq!(PresetKind::from_menu("10"), Some(Ollama));
    assert_eq!(PresetKind::from_menu("11"), Some(Custom));
    // Out-of-range / garbage → None (caller re-prompts).
    assert_eq!(PresetKind::from_menu("0"), None);
    assert_eq!(PresetKind::from_menu("12"), None);
    assert_eq!(PresetKind::from_menu("foo"), None);
    assert_eq!(PresetKind::from_menu(""), None);
}

#[test]
fn preset_kind_labels_are_nonempty() {
    // The menu prints each label; an empty label would render as a
    // bare number and confuse the user. Lock non-empty.
    for kind in PresetKind::ALL {
        assert!(
            !kind.label().is_empty(),
            "preset {:?} has empty label",
            kind
        );
        // Labels should not contain a leading/trailing space (they'd
        // misalign in the numbered list).
        assert_eq!(
            kind.label(),
            kind.label().trim(),
            "preset {:?} label has surrounding whitespace: {:?}",
            kind,
            kind.label()
        );
    }
}

// === End-to-end: wizard → apply → Config::load round-trip ===
//
// The per-prompt tests above lock the wizard's `collect()` decision
// logic. These two tests go one layer down: drive the full
// `wizard_for_test` → `apply` → `Config::load` cycle on a temp file
// and assert the disk state matches what the user "typed". Without
// these, a future PR could keep `collect()` green while breaking the
// write step (the pre-round-52 bug class).

fn temp_config() -> (tempfile::TempDir, Config) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let path = tmp.path().join("config.toml");
    let cfg = Config {
        path,
        llm: LlmConfig::default(),
        run_shell: RunShellConfig::default(),
    };
    (tmp, cfg)
}

#[test]
fn wizard_round_trip_writes_all_six_fields() {
    let (_tmp, cfg) = temp_config();
    let mut r = VecReader::new(&[
        "1",              // provider: DeepSeek
        "sk-roundtrip-1", // api_key
        "",               // model [deepseek-v4-flash]
        "",               // base_url
        "deepseek-v4-r1", // reasoning_model
        "y",              // thinking
        "1",              // scrub_level [aggressive]
    ]);
    let answers = wizard_for_test(&mut r).expect("wizard succeeds");
    apply(&cfg, &answers).expect("apply succeeds");

    // Reload via the same path the production CLI uses and assert the
    // 6 fields round-trip exactly. If `Config::replace_llm` is
    // broken (e.g. serializes the wrong section or drops a field on
    // a None merge), this test catches it.
    let loaded = Config::load(Some(&cfg.path)).expect("load succeeds");
    assert_eq!(loaded.llm.api_key.as_deref(), Some("sk-roundtrip-1"));
    assert_eq!(loaded.llm.model.as_deref(), Some("deepseek-v4-flash"));
    assert_eq!(
        loaded.llm.base_url.as_deref(),
        Some("https://api.deepseek.com/v1")
    );
    assert_eq!(
        loaded.llm.reasoning_model.as_deref(),
        Some("deepseek-v4-r1")
    );
    assert_eq!(loaded.llm.thinking, Some(true));
    assert_eq!(loaded.llm.scrub_level.as_deref(), Some("aggressive"));
}

#[test]
fn wizard_skip_preserves_existing_values_on_disk() {
    // The round-52 fix, scoped to the fields with skip-on-Enter
    // semantics. The wizard has TWO distinct prompt contracts:
    //
    // 1. "Use this default" — `model` / `base_url` on a non-Custom
    //    preset. Enter accepts the preset default. This is
    //    intentional and the UI shows the default in `[brackets]`
    //    so the user knows what Enter does. A user with a custom
    //    model on a preset URL is expected to type the model name
    //    explicitly on re-run, OR to use `kaya config set
    //    llm.model <name>` for surgical updates.
    //
    // 2. "Skip — keep on-disk value" — `reasoning_model` /
    //    `thinking` / `scrub_level`. Enter means "I don't want to
    //    touch this field; leave whatever's on disk". This is the
    //    round-52 fix. Pre-fix, `thinking` and `scrub_level` had
    //    implicit defaults (`false` / `"balanced"`) that Enter
    //    silently applied, clobbering a user's previously-tuned
    //    `thinking = true` / `scrub_level = "aggressive"`.
    //
    // This test locks contract #2 — the security-relevant flags
    // survive a re-run where the user only changes `api_key`.
    // Contract #1 has its own test below (`wizard_enter_on_model_url_uses_preset_default`)
    // so a future "make model skip too" PR is forced to update both
    // tests deliberately.
    let (_tmp, cfg) = temp_config();
    std::fs::write(
        &cfg.path,
        // Seeded with the SAME model/base_url the DeepSeek default
        // would produce, so the test isolates the skip-on-Enter
        // contract from the preset-default contract. reasoning_model
        // / thinking / scrub_level are non-default so a silent
        // clobber is detectable.
        "\
[llm]
api_key = \"sk-old-key\"
model = \"deepseek-v4-flash\"
base_url = \"https://api.deepseek.com/v1\"
reasoning_model = \"deepseek-v4-r1\"
thinking = true
scrub_level = \"aggressive\"
",
    )
    .expect("seed config");

    let mut r = VecReader::new(&[
        "1",          // provider: DeepSeek
        "sk-new-key", // api_key (the only field the user changes)
        "",           // model → Enter accepts preset default
        "",           // base_url → Enter accepts preset default
        "",           // reasoning_model → skip (preserves "deepseek-v4-r1")
        "",           // thinking → skip (preserves true; the round-52 fix)
        "",           // scrub_level → skip (preserves "aggressive"; the round-52 fix)
    ]);
    let answers = wizard_for_test(&mut r).expect("wizard succeeds");
    // The skip-on-Enter fields return None, not the preset default.
    assert_eq!(answers.thinking, None);
    assert_eq!(answers.scrub_level, None);
    // The use-this-default fields return Some(preset_default).
    assert_eq!(answers.model.as_deref(), Some("deepseek-v4-flash"));
    assert_eq!(
        answers.base_url.as_deref(),
        Some("https://api.deepseek.com/v1")
    );
    apply(&cfg, &answers).expect("apply succeeds");

    let loaded = Config::load(Some(&cfg.path)).expect("load succeeds");
    // The only field that actually changes is `api_key`.
    assert_eq!(loaded.llm.api_key.as_deref(), Some("sk-new-key"));
    // model / base_url keep the preset default (which happens to
    // match the seeded value here, so the assertion below is
    // observable in both the "clobber" and "preserve" interpretation
    // — the dedicated test for clobber-to-default is below).
    assert_eq!(loaded.llm.model.as_deref(), Some("deepseek-v4-flash"));
    assert_eq!(
        loaded.llm.base_url.as_deref(),
        Some("https://api.deepseek.com/v1")
    );
    // The two security-relevant flags must survive the re-run.
    assert_eq!(
        loaded.llm.reasoning_model.as_deref(),
        Some("deepseek-v4-r1")
    );
    assert_eq!(loaded.llm.thinking, Some(true));
    assert_eq!(loaded.llm.scrub_level.as_deref(), Some("aggressive"));
}

#[test]
fn wizard_enter_on_model_url_uses_preset_default() {
    // Locks the intentional contract #1 from the comment in
    // `wizard_skip_preserves_existing_values_on_disk` above:
    // pressing Enter on the model / base_url prompts for a non-Custom
    // preset accepts the preset default, NOT the on-disk value.
    // Pre-seeding with values that differ from the DeepSeek defaults
    // makes the clobber observable.
    let (_tmp, cfg) = temp_config();
    std::fs::write(
        &cfg.path,
        "\
[llm]
api_key = \"sk-old-key\"
model = \"claude-opus-4-8\"
base_url = \"https://my-custom-proxy.example.com/v1\"
",
    )
    .expect("seed config");

    let mut r = VecReader::new(&[
        "1",          // provider: DeepSeek
        "sk-new-key", // api_key (changed)
        "",           // model → Enter accepts DeepSeek default (clobbers "claude-opus-4-8")
        "",           // base_url → Enter accepts DeepSeek default (clobbers the proxy URL)
        "",           // reasoning_model → skip
        "",           // thinking → skip
        "",           // scrub_level → skip
    ]);
    let answers = wizard_for_test(&mut r).expect("wizard succeeds");
    apply(&cfg, &answers).expect("apply succeeds");

    let loaded = Config::load(Some(&cfg.path)).expect("load succeeds");
    assert_eq!(loaded.llm.api_key.as_deref(), Some("sk-new-key"));
    // Pre-round-52 model and base_url would have stayed (they always
    // returned Some); post-round-52 they STILL clobber to the preset
    // default. The skip-on-Enter contract applies only to the
    // optional / toggle fields. Users who want to preserve a custom
    // model on a preset URL must type it explicitly on re-run.
    assert_eq!(loaded.llm.model.as_deref(), Some("deepseek-v4-flash"));
    assert_eq!(
        loaded.llm.base_url.as_deref(),
        Some("https://api.deepseek.com/v1")
    );
}

#[test]
fn wizard_apply_validates_before_writing() {
    // `Config::replace_llm` calls `validate()` after merging and
    // before atomic_write. The wizard's collect() can't normally
    // produce a value validate() would reject (scrub-level free-text
    // was the only path), but `apply` is now the canonical writer
    // and the validate-on-write contract belongs to it. We exercise
    // it directly by passing a hand-crafted LlmConfig that
    // `validate()` rejects.
    use kaya_cli::config::ConfigError;
    let (_tmp, cfg) = temp_config();
    let bad = LlmConfig {
        scrub_level: Some("minimal".into()), // not in the validate() allowlist
        ..LlmConfig::default()
    };
    let err = Config::replace_llm(&cfg.path, &bad).expect_err("bad scrub must fail");
    assert!(
        matches!(err, ConfigError::Invalid(_)),
        "expected ConfigError::Invalid, got {:?}",
        err
    );
    // And nothing was written to disk.
    assert!(
        !cfg.path.exists(),
        "atomic_write must not run when validate fails"
    );
}
