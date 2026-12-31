pub mod config_cmd;
pub mod init;
pub mod run;

use clap::Subcommand;

#[derive(Subcommand, PartialEq, Debug, Clone)]
pub enum Command {
    /// Start an interactive REPL (default if no subcommand).
    Chat,
    /// Run a single prompt and exit.
    Run {
        /// The prompt to send to the agent.
        prompt: String,
    },
    /// Interactive first-time setup wizard. Walks you through
    /// provider preset, api_key, model, base_url, etc. and writes
    /// the resulting TOML atomically.
    Init,
    /// Show / get / set config values.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Print the resolved path of the config file.
    Where,
}

#[derive(Subcommand, PartialEq, Debug, Clone)]
pub enum ConfigAction {
    /// Print the effective config as TOML.
    Show,
    /// Print a single value at the given dotted key.
    Get { key: String },
    /// Set a value (string in v1).
    Set { key: String, value: String },
    /// Remove a key.
    Unset { key: String },
    /// Print the path of the loaded config file.
    Path,
}
