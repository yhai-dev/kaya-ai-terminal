//! 极简、零网络依赖的 `kaya-pty-host` 共享协议与路径契约库。

pub mod frame;
pub mod osc7501;
pub mod paths;
pub mod protocol;
pub mod types;

pub use frame::{encode_frame, read_frame, FrameKind};
pub use osc7501::{AgyWireQuery, AgyWireStatus, AgyWireTurnStatus, Osc7501Event, Osc7501Stripper};
pub use paths::{
    host_control_dir, registry_lock_path, registry_path, runtime_socket_dir, socket_path_for,
    token_file_path,
};
pub use protocol::{ControlRequest, ControlResponse, HostEvent};
pub use types::*;

#[cfg(test)]
#[path = "types_test.rs"]
mod tests;

#[cfg(test)]
#[path = "protocol_test.rs"]
mod protocol_tests;
