use serde::{Deserialize, Serialize};
/// 记忆作用域:全局生效 / 绑定项目路径 / 未绑定会话独立作用域。
/// wire 形态:`{"type":"global"}` / `{"type":"project","path":"/x"}` / `{"type":"unbound"}`。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "snake_case", tag = "type", content = "path")]
pub enum MemoryScope {
    /// 缺省 = global:仅存量反序列化默认与显式全局偏好使用;写入侧未绑定会话恒落 Unbound。
    #[default]
    Global,
    /// 规范化后的绝对路径(与 policy.rs trusted-root 同款规范化)。
    Project(String),
    /// 未绑定项目的会话独立作用域,绝不混入 Global。
    Unbound,
}
