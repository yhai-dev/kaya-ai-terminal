use std::path::PathBuf;

use clap::Parser;

use crate::commands::Command;

/// Parsed CLI arguments (shared between the binary and library).
#[derive(Parser, Debug)]
#[command(
    name = "kaya",
    version,
    about = "Headless CLI REPL for the kaya LLM agent"
)]
pub struct Cli {
    /// Path to a non-default config file.
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,

    /// Disable ANSI color codes (also respects NO_COLOR env).
    #[arg(long, global = true)]
    pub no_color: bool,

    /// Show reasoning chunks inline (default: hide).
    #[arg(long, global = true)]
    pub show_reasoning: bool,

    #[command(subcommand)]
    pub command: Option<Command>,
}
