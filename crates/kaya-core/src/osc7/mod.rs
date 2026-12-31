//! OSC 7 escape sequence parser. See `parser.rs` for the byte-level
//! scanner used by both the Tauri desktop app and the kaya-cli REPL.

pub mod parser;

pub use parser::{
    find_osc7_sentinel, machine_hostname, osc7_host_acceptable, parse_osc7_payload,
    refresh_machine_hostname, Osc7Scanner,
};
