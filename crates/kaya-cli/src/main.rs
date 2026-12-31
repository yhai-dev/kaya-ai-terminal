use std::process::ExitCode;

use clap::Parser;

use kaya_cli::commands::{self, Command};
use kaya_cli::config;
use kaya_cli::Cli;

mod input_guard;
mod llm_setup;
mod render;
mod repl;
mod shutdown;
// i18n 也声明 bin-local —— `chat_driver::run_one_turn` 需要从 `crate::i18n::LOCALE`
// 读 init() 设好的 locale,而 main.rs 直接通过 `kaya_cli::i18n::init()` 走 lib。
// 声明两份不冲突 —— 每个 mod 都从各自的 crate root 解析路径。
// `dead_code` 允许:bin 副本里大部分函数( `init` / `map_locale_str` 等)只有 lib 副本在用;
// bin 副本只 export `LOCALE` static 给 chat_driver。
#[allow(dead_code)]
mod i18n;

// `chat_driver` is declared bin-locally (matching the pattern of
// input_guard / llm_setup / render / repl / shutdown above) so the
// bin's `crate::chat_driver::` resolves in repl.rs. The lib's
// `pub mod chat_driver` exists separately for the integration tests
// in tests/*.rs (e.g. one_shot.rs uses `kaya_cli::chat_driver::TurnOutcome`).
mod chat_driver;

// Env-mutation lock re-export: llm_setup.rs / repl.rs / render.rs are
// compiled twice (lib copy + bin copy); both copies reference
// `crate::ENV_LOCK` — in the lib copy that resolves to the lib root's
// static, in the bin copy to this re-export. One shared mutex serializes
// every HOME/NO_COLOR-swapping test across all copies.
#[cfg(test)]
use kaya_cli::ENV_LOCK;

fn main() -> ExitCode {
    // i18n 必须第一个调(clap help / 子命令 t!() 都需要 locale 已设)。
    // KAYA_LOCALE env > sys-locale detection > "zh-CN" default.
    //
    // review 修复:bin 私有 `mod i18n` 与 lib `kaya_cli::i18n` 是两个独立编译单元，
    // static LOCALE 互不相通 —— repl 走 bin-local 副本，commands::run 走 lib 副本。
    // 启动时两份都初始化，保证 `kaya`（REPL）与 `kaya run` 在 `KAYA_LOCALE=en` 下
    // 都能读到一致的 LOCALE。
    crate::i18n::init();
    kaya_cli::i18n::init();
    // CLI 明确保持 direct；必须在 runtime 与任何 LLM client 创建前发布，避免停留在 Loading。
    kaya_core::net::proxy::install_direct_for_cli();
    // The REPL needs a tokio runtime for signal handling (and later,
    // for the agent loop in Task 11). We spin up a multi-threaded
    // runtime here so the binary stays a plain `fn main()` instead
    // of forcing `#[tokio::main]`.
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: failed to create tokio runtime: {e}");
            return ExitCode::from(1);
        }
    };
    match rt.block_on(run()) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(1)
        }
    }
}

async fn run() -> anyhow::Result<ExitCode> {
    let cli = Cli::parse();
    dispatch(cli).await
}

/// Command dispatch — kept free of `Cli::parse()` so the branch logic
/// is unit-testable without spawning the real binary (subprocess tests
/// don't contribute coverage).
async fn dispatch(cli: Cli) -> anyhow::Result<ExitCode> {
    // `where` is read-only: it must not create the config directory as a
    // side effect, so dispatch it before `Config::load`.
    if matches!(&cli.command, Some(Command::Where)) {
        println!("{}", config::Config::path()?.display());
        return Ok(ExitCode::SUCCESS);
    }
    // v3.0.7 安全审计 V1:~/.kaya 根与已知子目录统一收紧到 0o700
    // (Unix-only;只碰目录不碰文件),先于 Config::load 的目录创建。
    // best-effort:失败 warn 不阻断(只读挂载等异常布局)。
    if let Err(e) = kaya_core::data_root::ensure_secure_root() {
        eprintln!("warning: data root permission tightening failed: {e}");
    }
    // `init` is special: it writes a fresh config and exits. We need
    // the Config (for the resolved `path` field) but the wizard does
    // NOT need the chat loop's `LLMState`, so dispatch it BEFORE any
    // further state setup. `Config::load` creates an empty
    // `~/.kaya/` if the file doesn't exist yet — that's
    // exactly what `init` needs.
    if matches!(&cli.command, Some(Command::Init)) {
        let config = config::Config::load(cli.config.as_deref())?;
        commands::init::run(config)?;
        return Ok(ExitCode::SUCCESS);
    }
    let config = config::Config::load(cli.config.as_deref())?;
    match &cli.command {
        None | Some(Command::Chat) => repl::run(config, &cli).await.map(|()| ExitCode::SUCCESS),
        Some(Command::Run { prompt }) => commands::run::run(config, &cli, prompt.clone()).await,
        Some(Command::Config { action }) => {
            commands::config_cmd::run(config, action.clone())?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Init) | Some(Command::Where) => unreachable!("handled above"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaya_cli::commands::{Command, ConfigAction};
    use kaya_cli::Cli;

    // Shared env-mutation lock — re-exported at the bin crate root so all
    // copies of llm_setup/repl/render serialize on ONE mutex (see the
    // `use kaya_cli::ENV_LOCK` at the top of this file).
    use crate::ENV_LOCK;

    fn cli_with(cmd: Option<Command>) -> Cli {
        Cli {
            command: cmd,
            config: None,
            no_color: false,
            show_reasoning: false,
        }
    }

    #[tokio::test]
    async fn dispatch_where_resolves_config_path() {
        let _guard = ENV_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", tmp.path()) };

        let cli = cli_with(Some(Command::Where));
        let result = dispatch(cli).await;

        // 先恢复 HOME、再释放锁,最后才断言(见
        // dispatch_config_show_and_set 同一模式)—— 断言失败 unwind
        // 时 HOME 已还原,不会级联污染其它 HOME 依赖的测试。
        match prev_home {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        drop(_guard);

        let code = result.expect("where must succeed");
        assert_eq!(code, ExitCode::SUCCESS);
    }

    #[tokio::test]
    async fn dispatch_init_bails_without_tty() {
        let _guard = ENV_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", tmp.path()) };

        let cli = cli_with(Some(Command::Init));
        let result = dispatch(cli).await;

        // 同上:先恢复 HOME、再释放锁,最后才断言。
        match prev_home {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        drop(_guard);

        let err = result.expect_err("init without a TTY must bail with instructions");
        assert!(
            err.to_string().contains("interactive terminal"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn dispatch_config_show_and_set() {
        let _guard = ENV_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        // Windows CI 修复(2026-08-25):同 llm_setup —— Windows 上
        // get_home_dir 取 USERPROFILE,两个变量都钉到 tempdir。
        let prev_home = std::env::var_os("HOME");
        let prev_userprofile = std::env::var_os("USERPROFILE");
        unsafe { std::env::set_var("HOME", tmp.path()) };
        unsafe { std::env::set_var("USERPROFILE", tmp.path()) };

        let cli = cli_with(Some(Command::Config {
            action: ConfigAction::Show,
        }));
        let show = dispatch(cli).await;
        let cli = cli_with(Some(Command::Config {
            action: ConfigAction::Set {
                key: "llm.api_key".into(),
                value: "sk-dispatch-test".into(),
            },
        }));
        let set = dispatch(cli).await;
        let written = std::fs::read_to_string(tmp.path().join(".kaya").join("config.toml"))
            .map_err(|e| e.to_string());

        match prev_home {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        match prev_userprofile {
            Some(v) => unsafe { std::env::set_var("USERPROFILE", v) },
            None => unsafe { std::env::remove_var("USERPROFILE") },
        }
        drop(_guard);

        show.expect("config show must succeed");
        set.expect("config set must succeed");
        let written = written.expect("config set must write ~/.kaya/config.toml");
        assert!(written.contains("sk-dispatch-test"), "got: {written}");
    }
}
