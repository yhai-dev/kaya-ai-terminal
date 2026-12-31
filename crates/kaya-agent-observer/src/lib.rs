//! 无网络、无 shell、无 Tauri 的本机观察传输基础。
pub mod native;
pub mod transport;

// 两个二进制使用同一份白名单协议；helper 不依赖 kaya-core 的网络/LLM 图。
#[path = "../../kaya-core/src/agents/observation/adapters.rs"]
pub mod adapters;
#[path = "../../kaya-core/src/agents/observation/schema.rs"]
pub mod schema;
