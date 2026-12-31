//! Kimi 官方 OAuth 协议常量与设备元数据(Phase 3 Task 2)。
//!
//! 事实来源(2026-10-17 核对官方 [kimi-cli oauth.py](
//! https://raw.githubusercontent.com/MoonshotAI/kimi-cli/main/src/kimi_cli/auth/oauth.py)):
//!   - 设备授权:`POST {host}/api/oauth/device_authorization`(form 仅
//!     `client_id`);
//!   - 换 token / refresh:`POST {host}/api/oauth/token`;
//!   - 三个请求全带 `X-Msh-*` 头。kimi-cli 发六个,我们按隐私口径**只发
//!     四个** —— 不发 `X-Msh-Device-Model` / `X-Msh-Os-Version`(系统
//!     指纹;kimi-cli 的 Os-Version 是内核 build 串)。
//!
//! 隐私口径:
//!   - `X-Msh-Platform` 值**必须**是 `kimi_cli` —— 服务端按它放行,发
//!     `kimi_code_cli` 会被 403(MoonshotAI/kimi-code#636);
//!   - 设备名恒 `kaya-desktop`,**不发 hostname**;
//!   - `device_id` 是每 provider 随机 UUID(v4 hex),随 token 包持久化,
//!     refresh 沿用不轮换(设备元数据稳定)。
//!
//! kaya-core 不读 app 版本 —— [`DeviceMeta::version`] 由调用方传
//! (src-tauri 壳层 = app package version)。

/// Kimi 官方 public client_id(与 kimi-cli 同款;Phase 3 唯一可启动的
/// device_code 供应商)。
pub const KIMI_CLIENT_ID: &str = "17e5f671-d194-4dfb-9706-5516cb48c098";
/// device_authorization 端点路径(RFC 8628;host 由 `OAuthConfig` 提供,
/// overlay 已配 `https://auth.kimi.com`)。
pub const KIMI_DEVICE_AUTHORIZATION_PATH: &str = "/api/oauth/device_authorization";
/// token / refresh 端点路径(device_code 轮换与 refresh 共用同一端点)。
pub const KIMI_TOKEN_PATH: &str = "/api/oauth/token";
/// `X-Msh-Platform` 值。**必须**是 `kimi_cli`:服务端按它放行,
/// `kimi_code_cli` 会被 403。
pub const KIMI_PLATFORM: &str = "kimi_cli";
/// 设备名(恒值;不发 hostname / 系统指纹)。
pub const KIMI_DEVICE_NAME: &str = "kaya-desktop";
/// 上屏验证 URL 的 host 白名单(防恶意端点把用户诱导去钓鱼页)。
pub const KIMI_VERIFICATION_HOSTS: &[&str] = &["www.kimi.com", "kimi.com", "auth.kimi.com"];

/// `X-Msh-Version`(kaya 包版本,由 `DeviceMeta` 携带)。
///
/// 头名大小写:HTTP 头名大小写不敏感,`http` crate 内部统一小写
/// (hyper 出线也是小写,`HeaderName::from_static` 只收小写),故四个
/// 常量取小写形态 —— 协议文档里的 `X-Msh-*` 拼写只作对照。
pub const HEADER_VERSION: &str = "x-msh-version";
/// `X-Msh-Platform`(恒 `kimi_cli`)。
pub const HEADER_PLATFORM: &str = "x-msh-platform";
/// `X-Msh-Device-Name`(恒 `kaya-desktop`)。
pub const HEADER_DEVICE_NAME: &str = "x-msh-device-name";
/// `X-Msh-Device-Id`(每 provider 随机 UUID,随 token 包持久化)。
pub const HEADER_DEVICE_ID: &str = "x-msh-device-id";

/// 设备元数据(begin / poll / refresh 三次请求的 `X-Msh-*` 头来源)。
///
/// `device_id` 不是凭据(随机 UUID,服务端设备标识),Debug 照常可读;
/// token 包 Debug(Task 1)同样保留该字段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceMeta {
    pub device_id: String,
    /// 恒 [`KIMI_DEVICE_NAME`](helper 提供默认值)。
    pub device_name: String,
    /// 由调用方传(kaya-core 不读 app 版本)。
    pub version: String,
}

impl DeviceMeta {
    /// 默认设备名 + 调用方传入的 device_id / 版本。
    pub fn new(device_id: String, version: String) -> Self {
        Self {
            device_id,
            device_name: KIMI_DEVICE_NAME.to_string(),
            version,
        }
    }

    /// 全新设备身份:随机 device_id + 默认设备名 + 传入版本。
    pub fn generate(version: &str) -> Self {
        Self::new(generate_device_id(), version.to_string())
    }
}

/// 随机 device id:uuid v4 无连字符小写 hex(32 字符;与 kimi-cli
/// `uuid4().hex` 同形)。
pub fn generate_device_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// 组装四个 Kimi 请求头(begin / poll / refresh 全带)。
///
/// `None` = meta 里有值进不了 HTTP 头(含控制字符等,上游 bug 的产物)
/// —— 调用方按各自失败哨兵 fail-closed,绝不 panic(`RequestBuilder::
/// header` 对非法值会 panic,故这里先过 `HeaderValue::from_str` 校验)。
pub(crate) fn kimi_headers(meta: &DeviceMeta) -> Option<reqwest::header::HeaderMap> {
    let mut headers = reqwest::header::HeaderMap::new();
    for (name, value) in [
        (HEADER_PLATFORM, KIMI_PLATFORM),
        (HEADER_VERSION, meta.version.as_str()),
        (HEADER_DEVICE_NAME, meta.device_name.as_str()),
        (HEADER_DEVICE_ID, meta.device_id.as_str()),
    ] {
        let value = reqwest::header::HeaderValue::from_str(value).ok()?;
        headers.insert(reqwest::header::HeaderName::from_static(name), value);
    }
    Some(headers)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// device id = uuid v4 无连字符小写 hex(32 字符;与 kimi-cli
    /// `uuid4().hex` 同形),每次调用不同。
    #[test]
    fn generate_device_id_is_uuid4_hex() {
        let id = generate_device_id();
        assert_eq!(id.len(), 32, "uuid v4 simple 形态是 32 字符");
        assert!(
            id.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "只允许小写 hex: {id}"
        );
        assert_ne!(id, generate_device_id(), "每次必须新随机");
    }

    /// 官方常量形状:client_id / 端点路径 / platform 值必须是服务端
    /// 放行的形态(`kimi_code_cli` 会被 403 —— MoonshotAI/kimi-code#636)。
    #[test]
    fn official_constants_match_kimi_cli() {
        assert_eq!(KIMI_CLIENT_ID, "17e5f671-d194-4dfb-9706-5516cb48c098");
        assert_eq!(
            KIMI_DEVICE_AUTHORIZATION_PATH,
            "/api/oauth/device_authorization"
        );
        assert_eq!(KIMI_TOKEN_PATH, "/api/oauth/token");
        assert_eq!(KIMI_PLATFORM, "kimi_cli");
        assert_ne!(KIMI_PLATFORM, "kimi_code_cli");
        assert_eq!(KIMI_DEVICE_NAME, "kaya-desktop");
        assert_eq!(
            KIMI_VERIFICATION_HOSTS,
            &["www.kimi.com", "kimi.com", "auth.kimi.com"]
        );
    }

    /// 请求头恰好四个 Kimi 头,值取自 `DeviceMeta`;系统指纹头
    /// (device-model / os-version)绝不出现。
    #[test]
    fn kimi_headers_carry_device_meta_only() {
        let meta = DeviceMeta::new("dev-1".to_string(), "3.1.1".to_string());
        assert_eq!(meta.device_name, KIMI_DEVICE_NAME, "helper 提供默认设备名");
        let headers = kimi_headers(&meta).expect("合法 meta");
        assert_eq!(headers.get(HEADER_PLATFORM).unwrap(), KIMI_PLATFORM);
        assert_eq!(headers.get(HEADER_VERSION).unwrap(), "3.1.1");
        assert_eq!(headers.get(HEADER_DEVICE_NAME).unwrap(), KIMI_DEVICE_NAME);
        assert_eq!(headers.get(HEADER_DEVICE_ID).unwrap(), "dev-1");
        assert_eq!(headers.len(), 4, "只发四个头");
        assert!(!headers.contains_key("X-Msh-Device-Model"));
        assert!(!headers.contains_key("X-Msh-Os-Version"));
    }

    /// meta 含非法头值(控制字符)→ None(fail-closed,绝不 panic)。
    #[test]
    fn kimi_headers_reject_control_chars() {
        let meta = DeviceMeta::new("dev\n1".to_string(), "3.1.1".to_string());
        assert!(kimi_headers(&meta).is_none());
    }

    /// 全新设备身份:随机 id + 默认名 + 传入版本。
    #[test]
    fn device_meta_generate_builds_fresh_identity() {
        let meta = DeviceMeta::generate("3.1.1");
        assert_eq!(meta.device_id.len(), 32);
        assert_eq!(meta.device_name, KIMI_DEVICE_NAME);
        assert_eq!(meta.version, "3.1.1");
    }
}
