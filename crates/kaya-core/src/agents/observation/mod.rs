//! 原生生命周期只读观测与自动续接否决；不产生协调完成证明或授权。
pub const AUTOMATIC_CONTINUATION_PAUSED: &str = "agent_automatic_continuation_paused";
pub mod adapters;
pub mod feed;
pub mod fence;
pub mod fence_store;
pub mod identity;
pub mod registry;
pub mod schema;
pub mod screen;
pub mod transport;

pub use adapters::{capabilities, normalize};
pub use schema::*;

pub use fence::*;

pub use registry::AgentObservationRegistry;
