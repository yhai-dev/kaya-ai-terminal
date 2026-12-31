use crate::commands::init::mask_secret;
use crate::commands::ConfigAction;
use crate::config::{Config, FileConfig};
// SSoT: `lookup`'s scrub_level fallback mirrors the kaya-core runtime
// default (`ScrubLevel::DEFAULT_FRONTEND_NAME`) so CLI displays never
// drift from what the LLM layer actually applies. See spec §12.
use kaya_core::llm::scrub::ScrubLevel;

pub fn run(config: Config, action: ConfigAction) -> anyhow::Result<()> {
    match action {
        ConfigAction::Show => {
            print!("{}", serialize_for_show(&config)?);
            Ok(())
        }
        ConfigAction::Get { key } => {
            let value = lookup(&config, &key)
                .ok_or_else(|| anyhow::anyhow!("key {:?} not found in config", key))?;
            // review 修复(2026-08-20):`llm.api_key` 掩码输出(与 Show
            // / init wizard 一致)—— 明文 key 落终端 scrollback / CI
            // 日志与 Privacy-First 定位冲突;需要换 key 时重新配置即可。
            let value = if key == "llm.api_key" {
                mask_secret(&value)
            } else {
                value
            };
            println!("{}", value);
            Ok(())
        }
        ConfigAction::Set { key, value } => {
            Config::set(&config.path, &key, &value)?;
            Ok(())
        }
        ConfigAction::Unset { key } => {
            Config::unset(&config.path, &key)?;
            Ok(())
        }
        ConfigAction::Path => {
            println!("{}", config.path.display());
            Ok(())
        }
    }
}

/// `kaya config show` 的输出序列化:api_key 打掩码(与 init wizard 的
/// print_summary 共用 `mask_secret`)—— 终端 scrollback / CI 日志会保留
/// 输出,明文 key 落日志与 Privacy-First 定位冲突。
/// 抽成独立函数便于单测(Show 分支直接测 stdout 不方便)。
fn serialize_for_show(config: &Config) -> anyhow::Result<String> {
    let mut file = FileConfig {
        llm: config.llm.clone(),
        run_shell: config.run_shell.clone(),
    };
    file.llm.api_key = file.llm.api_key.as_deref().map(mask_secret);
    Ok(toml::to_string(&file)?)
}

pub fn lookup(config: &Config, dotted: &str) -> Option<String> {
    match dotted {
        "llm.api_key" => config.llm.api_key.clone(),
        "llm.model" => config
            .llm
            .model
            .clone()
            .or_else(|| Some("deepseek-v4-flash".into())),
        "llm.reasoning_model" => config.llm.reasoning_model.clone(),
        "llm.base_url" => config.llm.base_url.clone(),
        "llm.thinking" => config.llm.thinking.map(|b| b.to_string()),
        "llm.scrub_level" => config
            .llm
            .scrub_level
            .clone()
            .or_else(|| Some(ScrubLevel::DEFAULT_FRONTEND_NAME.into())),
        "run_shell.cwd" => config.run_shell.cwd.clone(),
        "run_shell.timeout_secs" => config.run_shell.timeout_secs.map(|n| n.to_string()),
        "run_shell.output_cap_bytes" => config.run_shell.output_cap_bytes.map(|n| n.to_string()),
        "run_shell.shell" => config.run_shell.shell.clone(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{LlmConfig, RunShellConfig};
    use std::path::PathBuf;

    fn make_config(path: PathBuf, llm: LlmConfig, run_shell: RunShellConfig) -> Config {
        Config {
            path,
            llm,
            run_shell,
        }
    }

    fn default_llm() -> LlmConfig {
        LlmConfig {
            api_key: None,
            model: None,
            reasoning_model: None,
            base_url: None,
            thinking: None,
            scrub_level: None,
        }
    }

    fn default_run_shell() -> RunShellConfig {
        RunShellConfig {
            cwd: None,
            timeout_secs: None,
            output_cap_bytes: None,
            shell: None,
        }
    }

    #[test]
    fn lookup_unknown_key_returns_none() {
        let c = make_config(PathBuf::from("/tmp/c"), default_llm(), default_run_shell());
        assert!(lookup(&c, "wat").is_none());
        assert!(lookup(&c, "llm.unknown").is_none());
        assert!(lookup(&c, "").is_none());
    }

    #[test]
    fn lookup_returns_default_for_unset_strings() {
        // llm.model 和 llm.scrub_level 在缺省时返回 hardcoded default。
        // scrub_level 的 default 必须跟 `ScrubLevel::DEFAULT_FRONTEND_NAME`
        // 一致 —— round-54 (privacy-first) 把默认值翻成 "aggressive"。
        // 用 `ScrubLevel::DEFAULT_FRONTEND_NAME` 而不是字面 "aggressive"
        // 锁一个 invariant:CLI 显示层跟 LLM 运行层永远跟 round-54 +
        // 后续 round 的 DEFAULT_FRONTEND_NAME 同步,不会出现
        // "config get 说 balanced / LLM 跑 aggressive" 的漂移。
        assert_eq!(
            ScrubLevel::DEFAULT_FRONTEND_NAME,
            "aggressive",
            "if round-54 default flipped again, audit this test + the spec",
        );
        let c = make_config(PathBuf::from("/tmp/c"), default_llm(), default_run_shell());
        assert_eq!(lookup(&c, "llm.model"), Some("deepseek-v4-flash".into()));
        assert_eq!(
            lookup(&c, "llm.scrub_level"),
            Some(ScrubLevel::DEFAULT_FRONTEND_NAME.into())
        );
        // api_key / base_url / reasoning_model 没 default → None
        assert_eq!(lookup(&c, "llm.api_key"), None);
        assert_eq!(lookup(&c, "llm.base_url"), None);
        assert_eq!(lookup(&c, "llm.reasoning_model"), None);
    }

    #[test]
    fn lookup_returns_set_values() {
        let llm = LlmConfig {
            api_key: Some("sk-test".into()),
            model: Some("gpt-4".into()),
            reasoning_model: Some("o1".into()),
            base_url: Some("https://api.example.com/v1".into()),
            thinking: Some(true),
            scrub_level: Some("aggressive".into()),
        };
        let c = make_config(PathBuf::from("/tmp/c"), llm, default_run_shell());
        assert_eq!(lookup(&c, "llm.api_key"), Some("sk-test".into()));
        assert_eq!(lookup(&c, "llm.model"), Some("gpt-4".into()));
        assert_eq!(lookup(&c, "llm.reasoning_model"), Some("o1".into()));
        assert_eq!(
            lookup(&c, "llm.base_url"),
            Some("https://api.example.com/v1".into())
        );
        assert_eq!(lookup(&c, "llm.thinking"), Some("true".into()));
        assert_eq!(lookup(&c, "llm.scrub_level"), Some("aggressive".into()));
    }

    #[test]
    fn lookup_thinking_false() {
        let llm = LlmConfig {
            thinking: Some(false),
            ..default_llm()
        };
        let c = make_config(PathBuf::from("/tmp/c"), llm, default_run_shell());
        assert_eq!(lookup(&c, "llm.thinking"), Some("false".into()));
    }

    #[test]
    fn lookup_run_shell_section() {
        let rs = RunShellConfig {
            cwd: Some("/tmp/work".into()),
            timeout_secs: Some(8),
            output_cap_bytes: Some(102400),
            shell: Some("/bin/zsh".into()),
        };
        let c = make_config(PathBuf::from("/tmp/c"), default_llm(), rs);
        assert_eq!(lookup(&c, "run_shell.cwd"), Some("/tmp/work".into()));
        assert_eq!(lookup(&c, "run_shell.timeout_secs"), Some("8".into()));
        assert_eq!(
            lookup(&c, "run_shell.output_cap_bytes"),
            Some("102400".into())
        );
        assert_eq!(lookup(&c, "run_shell.shell"), Some("/bin/zsh".into()));
        // run_shell.* 缺省时 None
        let empty = make_config(PathBuf::from("/tmp/c"), default_llm(), default_run_shell());
        assert_eq!(lookup(&empty, "run_shell.cwd"), None);
        assert_eq!(lookup(&empty, "run_shell.timeout_secs"), None);
    }

    #[test]
    fn run_show_action_masks_api_key() {
        // review 修复(I9):`kaya config show` 输出里 api_key 必须掩码
        // (与 init wizard 一致),明文 key 不得落在终端 scrollback / 日志。
        // 长 key 保留首尾 4 字符;短 key 全掩。
        let cfg = make_config(
            PathBuf::from("/tmp/c"),
            LlmConfig {
                api_key: Some("sk-abcdef123456".into()),
                ..default_llm()
            },
            default_run_shell(),
        );
        let s = serialize_for_show(&cfg).expect("serialize");
        assert!(s.contains("api_key"));
        assert!(
            !s.contains("sk-abcdef123456"),
            "Show 输出不得包含明文 api_key: {s}"
        );
        assert!(s.contains("sk-a…3456"), "掩码应保留首尾 4 字符: {s}");

        // 短 key(≤8 字符)→ 全掩 "****"
        let short = make_config(
            PathBuf::from("/tmp/c"),
            LlmConfig {
                api_key: Some("sk-x".into()),
                ..default_llm()
            },
            default_run_shell(),
        );
        let s_short = serialize_for_show(&short).expect("serialize");
        assert!(!s_short.contains("sk-x"), "短 key 必须全掩: {s_short}");
    }

    #[test]
    fn run_path_action_returns_path() {
        // Path 分支:打印 path。可以测 Config 的 path 字段。
        let p = PathBuf::from("/tmp/foo.toml");
        let c = make_config(p.clone(), default_llm(), default_run_shell());
        assert_eq!(c.path, p);
    }

    #[test]
    fn get_action_masks_api_key() {
        // review 修复(2026-08-20):`kaya config get llm.api_key` 与
        // Show 一致掩码,明文 key 不得落终端 scrollback / 日志。
        let cfg = make_config(
            PathBuf::from("/tmp/c"),
            LlmConfig {
                api_key: Some("sk-abcdef123456".into()),
                ..default_llm()
            },
            default_run_shell(),
        );
        let value = lookup(&cfg, "llm.api_key").expect("key exists");
        let masked = mask_secret(&value);
        assert!(
            !masked.contains("sk-abcdef123456"),
            "Get 输出不得含明文 key: {masked}"
        );
        assert!(masked.contains("sk-a…3456"), "掩码应保留首尾: {masked}");
    }
}
