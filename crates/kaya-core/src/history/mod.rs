//! Per-tab history file I/O. Used by the Tauri commands and
//! (eventually) the kaya-cli.

pub mod io;

pub use io::{
    append_tab_to_global_impl, copy_global_to_tab_impl, delete_history_impl, global_history_path,
    history_dir, history_path_for_tab, is_valid_tab_id, prune_history_orphans_impl,
    prune_history_orphans_impl_with_preserve, read_history_impl, write_history_impl,
};
