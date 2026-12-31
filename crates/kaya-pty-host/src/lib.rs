//! 极简无头 PTY 宿主核心（零网络、零 LLM、零 Tauri 依赖）。

pub mod ipc;
pub mod pty_os;
pub mod registry;
pub mod scrollback;
#[cfg(unix)]
pub mod server;
#[cfg(unix)]
pub mod server_dispatch;
pub mod session;
pub mod vt_state;

#[cfg(test)]
#[path = "ipc_test.rs"]
mod ipc_tests;

#[cfg(test)]
#[path = "pty_os_test.rs"]
mod pty_os_tests;

#[cfg(test)]
#[path = "registry_test.rs"]
mod registry_tests;

#[cfg(test)]
#[path = "scrollback_test.rs"]
mod scrollback_tests;

#[cfg(test)]
#[path = "server_dispatch_test.rs"]
mod server_dispatch_tests;

#[cfg(test)]
#[path = "server_test.rs"]
mod server_tests;

#[cfg(test)]
#[path = "session_test.rs"]
mod session_tests;

#[cfg(test)]
#[path = "vt_state_test.rs"]
mod vt_state_tests;
