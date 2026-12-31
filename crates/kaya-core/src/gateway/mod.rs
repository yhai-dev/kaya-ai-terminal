//! 本地模型网关(隐私优先):被驾驶 agent 的流量经 127.0.0.1 直通转发,
//! 出门前过可逆令牌化脱敏 + 真实凭证注入。设计:docs/superpowers/specs/2026-10-13-model-gateway-design.md
//! 分层纪律(§15.4):本模块不读 keychain / 模型库文件,路由数据全部来自壳层推送的 RouteSnapshot。
pub mod action;
pub mod adapters;
pub mod compatibility_log;
pub mod config;
pub mod consumer_capability;
pub mod fingerprint;
mod jsonl;
pub mod pipeline;
pub mod privacy_log;
#[cfg(any(test, feature = "qualification"))]
pub(crate) mod qualification_budget;
pub mod request_log;
pub mod restore;
mod schema;
pub mod server;
pub mod state;
pub mod supervisor_budget;
pub(crate) mod supervisor_wire;
pub mod tokenize;
pub mod upstream;
pub mod usage_parse;
