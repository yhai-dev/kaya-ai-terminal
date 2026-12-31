pub mod chat_driver;
pub mod cli;
pub mod commands;
pub mod config;
pub mod i18n;
pub mod input_guard;
pub mod llm_setup;
pub mod render;
pub mod repl;
pub mod shutdown;

pub use cli::Cli;
pub use commands::{init::PresetKind, Command, ConfigAction};

/// Shared lock serializing `std::env::set_var("HOME", …)` swaps across ALL
/// test modules that touch the process env — the bin crate compiles
/// llm_setup.rs / repl.rs / render.rs a second time as bin-local modules,
/// so a lock living in any single one of them can't coordinate the other
/// copies. NOT cfg(test)-gated: the bin's `cargo test` builds the lib
/// without the test cfg, so a test-only static would be invisible to the
/// bin's test modules. Each HOME/NO_COLOR-swapping test holds this before
/// mutating env.
///
/// `#[doc(hidden)]`: test plumbing only — the `pub` is forced by the bin
/// target linking the lib without test cfg (see above), not an API promise.
#[doc(hidden)]
pub static ENV_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
