//! `kaya init` — interactive first-time setup wizard.
//!
//! Without this, a fresh install had to read the README + run
//! `kaya config set llm.api_key …` by hand, and the user had to
//! know which `base_url` / `model` to pair with their provider. The
//! wizard replaces that with a 6-question flow that writes the same
//! TOML via `Config::set` (atomic_write under the hood), so `kaya`
//! works immediately on exit.
//!
//! Behavior:
//! - Non-interactive stdin (piped, CI, `nohup`) → refuse with a clear
//!   hint pointing at `kaya config set` instead of hanging on `read_line`.
//! - Config file already exists → confirm before clobbering (default
//!   no, so a re-run doesn't accidentally wipe the user's settings).
//! - Each question shows the default value in `[brackets]`; pressing
//!   Enter accepts it. `Ctrl+C` aborts cleanly without writing anything.
//!
//! Provider presets live in [`PresetKind`] — the table is the single source
//! of truth for both the human-facing labels and the `base_url` /
//! `model` defaults. To add a new provider: add a variant to
//! `PresetKind`, extend `ALL` / `label()` / `default_base_url()` /
//! `recommended_model()`, and the numbered menu auto-reflects the new
//! choice. 菜单顺序与桌面 `src/components/Settings.tsx::PRESETS`
//! 保持一致(2026-09-04 对齐,降低两侧对表成本)。
//!
//! Tests in `tests/init.rs` lock the wizard's I/O contract end-to-end:
//! feeding canned input via `wizard_for_test` (which swaps the prompt
//! reader) so a future "let's just call `config set` in a loop" PR
//! fails loudly.

use std::io::{self, IsTerminal, Write};

use crate::config::{Config, LlmConfig};

/// One of the built-in provider presets. `Custom` is special: no
/// default `base_url` (user types one in), no `recommended_model`
/// hint beyond the generic catch-all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresetKind {
    DeepSeek,
    OpenAI,
    OpenRouter,
    Ollama,
    Moonshot,
    MiniMax,
    Glm,
    OpenCodeZen,
    Qwen,
    SiliconFlow,
    Custom,
}

impl PresetKind {
    /// All preset variants in display order. Used by the menu prompt
    /// to print the numbered list and by `from_menu` to parse the
    /// 1-based selection. 顺序与桌面
    /// `src/components/Settings.tsx::PRESETS` 对齐(2026-09-04)。
    pub const ALL: &'static [PresetKind] = &[
        Self::DeepSeek,
        Self::Moonshot,
        Self::Glm,
        Self::MiniMax,
        Self::Qwen,
        Self::SiliconFlow,
        Self::OpenCodeZen,
        Self::OpenAI,
        Self::OpenRouter,
        Self::Ollama,
        Self::Custom,
    ];

    /// Human-facing label printed in the menu.
    pub fn label(self) -> &'static str {
        match self {
            Self::DeepSeek => "DeepSeek",
            Self::OpenAI => "OpenAI",
            Self::OpenRouter => "OpenRouter",
            Self::Ollama => "Ollama (local)",
            Self::Moonshot => "Kimi (Moonshot)",
            Self::MiniMax => "MiniMax",
            Self::Glm => "GLM (Zhipu)",
            Self::OpenCodeZen => "OpenCode Zen",
            Self::Qwen => "Qwen (DashScope)",
            Self::SiliconFlow => "SiliconFlow",
            Self::Custom => "Custom (OpenAI-compatible)",
        }
    }

    /// Canonical OpenAI-compatible base URL. Empty for `Custom` —
    /// the wizard prompts for one explicitly.
    fn default_base_url(self) -> &'static str {
        match self {
            Self::DeepSeek => "https://api.deepseek.com/v1",
            Self::OpenAI => "https://api.openai.com/v1",
            Self::OpenRouter => "https://openrouter.ai/api/v1",
            Self::Ollama => "http://localhost:11434/v1",
            Self::Moonshot => "https://api.moonshot.cn/v1",
            Self::MiniMax => "https://api.minimaxi.com/v1",
            Self::Glm => "https://open.bigmodel.cn/api/paas/v4",
            Self::OpenCodeZen => "https://opencode.ai/zen/v1",
            Self::Qwen => "https://dashscope.aliyuncs.com/compatible-mode/v1",
            Self::SiliconFlow => "https://api.siliconflow.cn/v1",
            Self::Custom => "",
        }
    }

    /// Recommended chat model for this preset. Matches the project's
    /// post-v13 default for DeepSeek (`deepseek-v4-flash`); other
    /// presets pick a sensible mid-tier default the user can override.
    /// 与桌面 Settings.tsx::PRESETS 保持一致(Moonshot 的
    /// `moonshot-v1-8k` 已于 2026-08-31 下线,换代到 kimi-k2.6;
    /// OpenCode Zen 只有部分模型走 chat-completions 端点,默认给
    /// glm-5.2)。
    fn recommended_model(self) -> &'static str {
        match self {
            Self::DeepSeek => "deepseek-v4-flash",
            Self::OpenAI => "gpt-4o-mini",
            Self::OpenRouter => "anthropic/claude-sonnet-4-6",
            Self::Ollama => "llama3.1:8b",
            Self::Moonshot => "kimi-k2.6",
            Self::MiniMax => "MiniMax-M3",
            Self::Glm => "glm-5.2",
            Self::OpenCodeZen => "glm-5.2",
            Self::Qwen => "qwen-plus",
            Self::SiliconFlow => "Qwen/Qwen3-32B",
            Self::Custom => "",
        }
    }

    /// Whether this preset requires an API key. Ollama typically
    /// accepts any string (or empty) — the wizard still asks but
    /// pre-fills `"ollama"` so the user can just press Enter.
    fn needs_api_key(self) -> bool {
        match self {
            // Ollama doesn't enforce auth, but rig requires SOME
            // string for the Authorization header. Pre-fill "ollama".
            Self::Ollama => false,
            _ => true,
        }
    }

    /// Parse the menu selection (1-based) into a `PresetKind`. Returns
    /// `None` for out-of-range / non-numeric input so the caller can
    /// re-prompt. NOTE: `n.checked_sub(1)` is required because `n - 1`
    /// panics in debug mode on `0` (and silently wraps in release) —
    /// the test `preset_kind_from_menu_parses_all_presets` covers the
    /// `0` / out-of-range / non-numeric cases that would have tripped
    /// that underflow before round-50.
    pub fn from_menu(s: &str) -> Option<Self> {
        let n: usize = s.trim().parse().ok()?;
        Self::ALL.get(n.checked_sub(1)?).copied()
    }
}

/// Inputs collected by the wizard. Held as plain strings so the
/// `Config::set` calls at the end can reuse the existing atomic_write
/// path — no separate "init-write" branch in `config.rs`.
#[derive(Debug, Clone, Default)]
pub struct InitAnswers {
    pub api_key: Option<String>,
    pub model: Option<String>,
    pub base_url: Option<String>,
    pub reasoning_model: Option<String>,
    pub thinking: Option<bool>,
    pub scrub_level: Option<String>,
}

/// Trait over stdin reading so the wizard is unit-testable without
/// piping real fds. The production impl is [`StdinReader`]; tests
/// inject a canned `Vec<String>`.
pub trait PromptReader {
    fn read_line(&mut self, prompt: &str) -> io::Result<String>;
}

pub struct StdinReader;

impl PromptReader for StdinReader {
    fn read_line(&mut self, prompt: &str) -> io::Result<String> {
        print!("{prompt}");
        io::stdout().flush()?;
        let mut buf = String::new();
        let n = io::stdin().read_line(&mut buf)?;
        // Strip the trailing newline + any CR (Windows-piped input
        // can have CRLF).
        if buf.ends_with('\n') {
            buf.pop();
            if buf.ends_with('\r') {
                buf.pop();
            }
        }
        // EOF without any input → return empty string; the wizard
        // treats this like Enter (accept default).
        let _ = n;
        Ok(buf)
    }
}

/// Run the wizard against the production stdin. Called from
/// `main.rs::run()` when the user invokes `kaya init`.
pub fn run(config: Config) -> anyhow::Result<()> {
    if !io::stdin().is_terminal() {
        anyhow::bail!(
            " kaya init requires an interactive terminal (stdin is not a TTY).\n\
             Set the values manually instead:\n\
               kaya config set llm.api_key <key>\n\
               kaya config set llm.base_url <url>     # e.g. https://api.deepseek.com/v1\n\
               kaya config set llm.model    <model>   # e.g. deepseek-v4-flash\n\
             Or pipe answers in via `echo -e '1\\nsk-...\\n' | kaya init` (untested; the \
             wizard is designed for interactive use)."
        );
    }

    println!("kaya first-time setup");
    println!("=======================");
    println!("Config will be written to: {}", config.path.display());
    if config.path.exists() {
        println!(
            "\n⚠  A config file already exists at the above path. Re-running init\n\
             will overwrite it. Your previous values will be LOST unless you\n\
             back the file up first.\n"
        );
        let confirm = StdinReader.read_line("Type 'yes' to continue, anything else to abort: ")?;
        if confirm.trim() != "yes" {
            println!("Aborted. Existing config left untouched.");
            return Ok(());
        }
    }
    println!();

    let mut reader = StdinReader;
    let answers = collect(&mut reader)?;
    apply(&config, &answers)?;
    print_summary(&answers);
    Ok(())
}

/// Run the wizard with an injected reader (used by `tests/init.rs`).
pub fn wizard_for_test(reader: &mut dyn PromptReader) -> anyhow::Result<InitAnswers> {
    collect(reader)
}

/// Pure decision logic — separated from I/O so the tests can drive
/// it deterministically. Each step has a clear default; pressing
/// Enter accepts it.
fn collect(reader: &mut dyn PromptReader) -> anyhow::Result<InitAnswers> {
    // ── 1. Provider preset ──
    println!("Pick your LLM provider:");
    for (i, kind) in PresetKind::ALL.iter().enumerate() {
        println!("  {}. {}", i + 1, kind.label());
    }
    let preset = loop {
        let raw = reader.read_line("Provider [1]: ")?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            break PresetKind::DeepSeek;
        }
        match PresetKind::from_menu(trimmed) {
            Some(p) => break p,
            None => println!("  please enter a number 1–{}", PresetKind::ALL.len()),
        }
    };
    println!("→ {}\n", preset.label());

    // ── 2. API key ──
    let api_key = if preset.needs_api_key() {
        // review 修复:prompt 不再宣称 "input is hidden"。当前实现只做
        // stdin read_line,没有 termios ECHO 关闭 —— 输入过程在终端完全
        // 可见(肩窥 / shell scrollback)。宣称 hidden 是错误承诺,改诚实文案。
        let prompt =
            "API key (paste it then press Enter; note: input is visible in the terminal): ";
        let raw = reader.read_line(prompt)?;
        let trimmed = raw.trim().to_string();
        if trimmed.is_empty() {
            anyhow::bail!("API key cannot be empty for {}.", preset.label());
        }
        Some(trimmed)
    } else {
        // Ollama doesn't require auth, but rig's OpenAI provider still
        // needs a non-empty Authorization header value. Pre-fill
        // "ollama" so the user can just press Enter.
        let raw = reader
            .read_line("API key (Ollama usually accepts any string; press Enter for 'ollama'): ")?;
        let trimmed = raw.trim();
        Some(if trimmed.is_empty() {
            "ollama".to_string()
        } else {
            trimmed.to_string()
        })
    };

    // ── 3. Model ──
    let default_model = preset.recommended_model();
    let model_prompt = if default_model.is_empty() {
        "Model name: ".to_string()
    } else {
        format!("Model [{default_model}]: ")
    };
    let model_input = reader.read_line(&model_prompt)?;
    let model_trimmed = model_input.trim();
    let model = if model_trimmed.is_empty() {
        if default_model.is_empty() {
            anyhow::bail!("Model name cannot be empty for Custom provider.");
        }
        Some(default_model.to_string())
    } else {
        Some(model_trimmed.to_string())
    };

    // ── 4. Base URL ──
    let default_url = preset.default_base_url();
    let url_prompt = if default_url.is_empty() {
        "Base URL (OpenAI-compatible, e.g. https://your-proxy.example.com/v1): ".to_string()
    } else {
        format!("Base URL [{default_url}]: ")
    };
    let url_input = reader.read_line(&url_prompt)?;
    let url_trimmed = url_input.trim();
    let base_url = if url_trimmed.is_empty() {
        if default_url.is_empty() {
            anyhow::bail!("Base URL cannot be empty for Custom provider.");
        }
        Some(default_url.to_string())
    } else {
        Some(url_trimmed.to_string())
    };

    // ── 5. Reasoning model (optional) ──
    let reasoning_input = reader
        .read_line("Reasoning model for `kaya audit evaluate` (optional, Enter to skip): ")?;
    let reasoning_trimmed = reasoning_input.trim();
    let reasoning_model = if reasoning_trimmed.is_empty() {
        None
    } else {
        Some(reasoning_trimmed.to_string())
    };

    // ── 6. Thinking mode ──
    // Empty input → `None` (skip — keep the on-disk value). This is
    // the re-run path: a user with `thinking = true` in their existing
    // config who runs `kaya init` to refresh their api_key can now
    // press Enter on the thinking prompt and have their toggle
    // preserved. Explicit `y` / `n` still sets the value; unrecognised
    // input re-prompts (was silently coerced to `false` pre-round-52).
    let thinking = loop {
        let thinking_input = reader
            .read_line("Enable chain-of-thought reasoning? (y/N, Enter to keep existing): ")?;
        match thinking_input.trim().to_lowercase().as_str() {
            "" => break None,
            "y" | "yes" | "true" | "1" => break Some(true),
            "n" | "no" | "false" | "0" => break Some(false),
            _ => println!("  please answer y, n, or press Enter to keep existing"),
        }
    };

    // ── 7. Scrub level ──
    // Same skip-on-Enter contract as `thinking`. The free-text passthrough
    // that pre-round-52 accepted (e.g. `"minimal"`) was inconsistent
    // with `validate()` — which only allows `aggressive|balanced|strict`
    // — and let the wizard write a value the next `Config::load` would
    // reject. The 1/2/3 menu is the only path; the re-prompt loop
    // surfaces the "you typed garbage" case instead of silently
    // forwarding to a doomed-on-load value.
    println!("\nSecret / PII scrubbing level (applied to LLM tool output):");
    // Round-54 (2026-06-25, privacy-first): the default flipped from
    // "balanced" to "aggressive" (mirrors `ScrubLevel::DEFAULT_FRONTEND_NAME`
    // in crates/kaya-core/src/llm/scrub.rs and the desktop Settings UI
    // "(默认)" marker). The wizard used to label balanced as DEFAULT and
    // number it 2; that's the exact drift round-54 set out to eliminate,
    // so we re-ordered the menu to put "aggressive — DEFAULT" first, then
    // matched the prompt's `[N]` hint to that position.
    println!("  1. aggressive  — DEFAULT (privacy-first). MOST redacting (recommended for shared machines)");
    println!("  2. balanced    — Catches PEM keys, AWS keys, common tokens");
    println!("  3. strict      — LEAST redacting. Only highest-confidence secrets");
    let scrub_level = loop {
        let scrub_input = reader.read_line("Scrub level [1, Enter to keep existing]: ")?;
        match scrub_input.trim() {
            "" => break None,
            "1" => break Some("aggressive".to_string()),
            "2" => break Some("balanced".to_string()),
            "3" => break Some("strict".to_string()),
            _ => println!("  please enter 1, 2, 3, or press Enter to keep existing"),
        }
    };

    Ok(InitAnswers {
        api_key,
        model,
        base_url,
        reasoning_model,
        thinking,
        scrub_level,
    })
}

/// Persist the wizard's answers in one read-modify-validate-write
/// cycle. Using `Config::replace_llm` (not six sequential `Config::set`
/// calls) means:
/// - the file is rewritten exactly once, so a Ctrl+C between prompts
///   can't leave a partial-write state where only the first N fields
///   landed;
/// - `validate()` runs on the post-merge state, so a wizard that
///   somehow collected an out-of-range / unknown enum value fails
///   loudly here instead of at the next `kaya` launch;
/// - `None` fields in `InitAnswers` ("user pressed Enter to skip")
///   preserve the on-disk value via `merge_llm`, so a re-run of init
///   doesn't silently clobber a previously-tuned `thinking` or
///   `scrub_level`.
///
/// Made `pub` for the round-trip test in `tests/init.rs`; the
/// production call site is `run()` in this file.
pub fn apply(config: &Config, answers: &InitAnswers) -> anyhow::Result<()> {
    let new_llm = LlmConfig {
        api_key: answers.api_key.clone(),
        model: answers.model.clone(),
        reasoning_model: answers.reasoning_model.clone(),
        base_url: answers.base_url.clone(),
        thinking: answers.thinking,
        scrub_level: answers.scrub_level.clone(),
    };
    Config::replace_llm(&config.path, &new_llm)?;
    Ok(())
}

/// 保留前 4 + 后 4 字符,中间省略 —— 用户能确认贴对了 key 又不泄露明文。
/// review 修复:按 char 切,不按字节 —— 旧实现 `split_at(s.len()-4)` /
/// `&head[..4]` 的字节下标落在多字节 UTF-8 字符内部会 panic。
/// `pub(crate)`:init wizard 的 print_summary 与 `kaya config show`
/// (commands/config_cmd.rs)共用同一个掩码实现。
pub fn mask_secret(s: &str) -> String {
    let n = s.chars().count();
    if n <= 8 {
        return "****".to_string();
    }
    let head: String = s.chars().take(4).collect();
    let tail: String = s.chars().skip(n - 4).collect();
    format!("{head}…{tail}")
}

fn print_summary(answers: &InitAnswers) {
    println!("\n✓ Config written. Effective settings:");
    // review 修复:api_key 打掩码而不是明文 —— 终端 scrollback / CI 日志
    // 会保留输出,明文 key 落在日志里与 Privacy-First 定位冲突。
    println!(
        "  llm.api_key         = {}",
        answers
            .api_key
            .as_deref()
            .map(mask_secret)
            .unwrap_or_else(|| "(unchanged)".to_string())
    );
    println!(
        "  llm.model           = {}",
        answers.model.as_deref().unwrap_or("(unchanged)")
    );
    println!(
        "  llm.base_url        = {}",
        answers.base_url.as_deref().unwrap_or("(unchanged)")
    );
    println!(
        "  llm.reasoning_model = {}",
        answers
            .reasoning_model
            .as_deref()
            // The wizard's "Enter" path returns `None`; the on-disk
            // value (if any) is preserved by `apply`. `(unchanged)` is
            // the accurate label here — pre-round-52 the summary said
            // `(unset — ...)` and lied about on-disk state.
            .unwrap_or("(unchanged — audit judge will fall back to llm.model)")
    );
    println!(
        "  llm.thinking        = {}",
        answers
            .thinking
            .map(|b| b.to_string())
            .unwrap_or_else(|| "(unchanged)".into())
    );
    println!(
        "  llm.scrub_level     = {}",
        answers.scrub_level.as_deref().unwrap_or("(unchanged)")
    );
    println!("\nNext: run `kaya` to start the interactive REPL.");
    println!("To re-run setup later: `kaya config show` to review, or `kaya init` again.");
    // Hint at the `--show-reasoning` flag so users who turned thinking
    // on know to flip it for visibility.
    println!("Tip: if you enabled thinking, pass `--show-reasoning` to see the chain-of-thought.");
}

#[cfg(test)]
mod tests {
    use super::mask_secret;

    #[test]
    fn mask_secret_masks_short_secrets() {
        // ≤ 8 char 全掩码(空串 / 边界 8)。
        assert_eq!(mask_secret(""), "****");
        assert_eq!(mask_secret("sk-12345"), "****");
    }

    #[test]
    fn mask_secret_keeps_first4_and_last4() {
        assert_eq!(mask_secret("sk-abcdef123456"), "sk-a…3456");
        // 9 char(刚超阈值)→ 前 4 + … + 后 4。
        assert_eq!(mask_secret("abcdefghi"), "abcd…fghi");
    }

    /// review 修复回归锁:多字节 UTF-8 字符不能 panic —— 旧实现按字节
    /// `split_at` / 切片,下标落在 char 内部直接 panic。输出格式不变:
    /// 前 4 char + … + 后 4 char。
    #[test]
    fn mask_secret_handles_multibyte_utf8() {
        // 每个汉字 3 字节:字节数 18 > 8,但 char 数 6 ≤ 8 → 全掩码。
        assert_eq!(mask_secret("密钥测试关闭"), "****");
        // 12 char(含多字节)→ 前 4 char + … + 后 4 char。
        assert_eq!(mask_secret("密钥abcde12345"), "密钥ab…2345");
        // emoji(4 字节 char)混合。
        assert_eq!(mask_secret("🔑🔑🔑🔑abcde"), "🔑🔑🔑🔑…bcde");
    }
}
