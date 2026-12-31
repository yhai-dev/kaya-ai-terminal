//! kaya 部署维度:region(cn | intl) × staging(staging | prod)。
//!
//! region 由 bundle identifier 在 boot 时权威判定(与 staging 同源),
//! 任何运行时不切换。cn 值逐字保留既有行为。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Region {
    Cn = 0,
    Intl = 1,
}

fn worktree_profile_id_with_prefix<'a>(identifier: &'a str, prefix: &str) -> Option<&'a str> {
    identifier.strip_prefix(prefix).filter(|suffix| {
        suffix.len() == 12
            && suffix
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })
}

pub fn worktree_profile_id(identifier: &str) -> Option<&str> {
    worktree_profile_id_with_prefix(identifier, "com.kaya.dev.")
        .or_else(|| worktree_profile_id_with_prefix(identifier, "com.kaya.intl.dev."))
}

fn is_worktree_dev_identifier(identifier: &str, prefix: &str) -> bool {
    worktree_profile_id_with_prefix(identifier, prefix).is_some()
}

impl Region {
    pub const fn usage_deployment(self) -> kaya_core::usage_stats::UsageDeployment {
        match self {
            Self::Cn => kaya_core::usage_stats::UsageDeployment::Cn,
            Self::Intl => kaya_core::usage_stats::UsageDeployment::Intl,
        }
    }

    pub fn from_identifier(identifier: &str) -> Region {
        match identifier {
            "com.kaya.intl" | "com.kaya.intl.dev" => Region::Intl,
            // intl profile 形态预留;当前 launcher 只产出 cn dev。
            _ if is_worktree_dev_identifier(identifier, "com.kaya.intl.dev.") => Region::Intl,
            _ => Region::Cn,
        }
    }

    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub const fn from_u8(v: u8) -> Region {
        match v {
            1 => Region::Intl,
            _ => Region::Cn,
        }
    }
}

/// staging 判定与 region 同源:identifier 是 boot 时唯一权威信号。
/// 四标识符矩阵:com.kaya / com.kaya.intl → prod,com.kaya.dev /
/// com.kaya.intl.dev → staging;worktree dev 额外接受带 12 位小写
/// 字母数字 profile 后缀的受控 dev identifier。
///
/// ⚠️ code-review round 修复:intl 线曾只认 `com.kaya.dev`(lib.rs 内联),
/// intl staging 构建(com.kaya.intl.dev)会静默 boot 成 staging=false
/// —— 读 prod keychain 命名空间 + 打 prod 刷新,重启必登出、staging/prod
/// 串号。抽成纯函数 + 下方全矩阵测试锁死。
pub fn staging_from_identifier(identifier: &str) -> bool {
    matches!(identifier, "com.kaya.dev" | "com.kaya.intl.dev")
        || is_worktree_dev_identifier(identifier, "com.kaya.dev.")
        || is_worktree_dev_identifier(identifier, "com.kaya.intl.dev.")
}

const PROD_OAUTH_HOSTS: &[&str] = &[
    "www.yunhouai.com",
    "yunhouai.com",
    "yhai.dev",
    "www.yhai.dev",
    "api.yhai.dev",
];

fn normalized_origin_slice(raw: &str) -> Option<&str> {
    let trimmed = raw.trim().trim_end_matches('/');
    (!trimmed.is_empty() && !trimmed.bytes().any(|b| b.is_ascii_whitespace())).then_some(trimmed)
}

fn parse_origin(raw: &str) -> Option<url::Url> {
    let parsed = url::Url::parse(normalized_origin_slice(raw)?).ok()?;
    let valid = matches!(parsed.scheme(), "http" | "https")
        && parsed.host_str().is_some()
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.query().is_none()
        && parsed.fragment().is_none()
        && parsed.path() == "/";
    valid.then_some(parsed)
}

/// 将合法 origin 规范化为小写 `scheme://host[:non_default_port]`（去除尾斜杠、默认端口与 FQDN 尾点）。
pub(crate) fn canonical_origin(raw: &str) -> Option<String> {
    let parsed = parse_origin(raw)?;
    let host = parsed
        .host_str()?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    Some(match parsed.port() {
        Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
        None => format!("{}://{host}", parsed.scheme()),
    })
}

fn resolve_origin(override_val: Option<&'static str>, prod_fallback: &'static str) -> &'static str {
    override_val
        .and_then(normalized_origin_slice)
        .filter(|slice| parse_origin(slice).is_some())
        .unwrap_or(prod_fallback)
}

fn is_prod_oauth_host(url: &url::Url) -> bool {
    url.host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
        .is_some_and(|h| PROD_OAUTH_HOSTS.contains(&h.as_str()))
}

pub(crate) fn staging_oauth_bridge_configured_with(
    users_override: Option<&str>,
    website_override: Option<&str>,
) -> bool {
    match (
        users_override.and_then(parse_origin),
        website_override.and_then(parse_origin),
    ) {
        (Some(u), Some(w)) => !is_prod_oauth_host(&u) && !is_prod_oauth_host(&w),
        _ => false,
    }
}

/// staging 浏览器 OAuth 仅在编译期显式注入双端非生产 origin 时放行,
/// 避免未配置或误配生产域名的开发版打到生产 bridge 误唤起正式版 scheme。
pub fn staging_oauth_bridge_configured(region: Region) -> bool {
    match region {
        Region::Cn => staging_oauth_bridge_configured_with(
            option_env!("KAYA_STAGING_USERS_BASE"),
            option_env!("KAYA_STAGING_WEBSITE_BASE"),
        ),
        Region::Intl => staging_oauth_bridge_configured_with(
            option_env!("KAYA_STAGING_INTL_USERS_BASE"),
            option_env!("KAYA_STAGING_INTL_WEBSITE_BASE"),
        ),
    }
}

/// users 服务 origin:OAuth redirect / refresh / logout / builtin chat 直连。
/// cn 与 website origin 相同(www 网关代理 /auth/*);intl 独立 api 子域。
/// staging=true 时优先读取编译期 `KAYA_STAGING_*` 环境变量,未配置则回退至生产 origin。
pub fn users_base(region: Region, staging: bool) -> &'static str {
    match (region, staging) {
        (Region::Cn, true) => resolve_origin(
            option_env!("KAYA_STAGING_USERS_BASE"),
            "https://www.yunhouai.com",
        ),
        (Region::Cn, false) => "https://www.yunhouai.com",
        (Region::Intl, true) => resolve_origin(
            option_env!("KAYA_STAGING_INTL_USERS_BASE"),
            "https://api.yhai.dev",
        ),
        (Region::Intl, false) => "https://api.yhai.dev",
    }
}

/// website origin:bridge / pricing / console / update check / downloads。
/// staging=true 时优先读取编译期 `KAYA_STAGING_*` 环境变量,未配置则回退至生产 origin。
pub fn website_base(region: Region, staging: bool) -> &'static str {
    match (region, staging) {
        (Region::Cn, true) => resolve_origin(
            option_env!("KAYA_STAGING_WEBSITE_BASE"),
            "https://www.yunhouai.com",
        ),
        (Region::Cn, false) => "https://www.yunhouai.com",
        (Region::Intl, true) => resolve_origin(
            option_env!("KAYA_STAGING_INTL_WEBSITE_BASE"),
            "https://yhai.dev",
        ),
        (Region::Intl, false) => "https://yhai.dev",
    }
}

/// keychain service namespace,与 identifier / scheme 隔离对齐。
///
/// ⚠️ 这只覆盖**登录态与 variant 级 secret**(kaya 自身登录 token、裸
/// llm_api_key、search / channel 凭据)。per-entry BYOK key
/// (`llm_api_key_<entry_id>`)自 2026-10-07 起、供应商 OAuth token
/// (`llm_oauth_<provider_id>`,Phase 3)自 2026-10-17 起,都走
/// [`byok_keychain_service`] 的跨 variant 共享命名空间。
///
/// ⚠️ 2026-10-21 起 macOS 不再使用本 service 存储(全部 secret 收敛进
/// 统一条目 `com.kaya.byok` / `vault`,variant 域以 `authv:<tag>:` 前缀
/// 做字段级隔离,见 [`keychain_variant_tag`]);本函数仅 Windows Legacy
/// 布局与 macOS 旧条目迁移源探测使用。
pub fn keychain_service(region: Region, staging: bool) -> &'static str {
    match (region, staging) {
        (Region::Cn, true) => "com.kaya.dev.auth",
        (Region::Cn, false) => "com.kaya.auth",
        (Region::Intl, true) => "com.kaya.intl.dev.auth",
        (Region::Intl, false) => "com.kaya.intl.auth",
    }
}

/// 统一模型库 provider 凭据(`llm_api_key_<entry_id>` 与供应商 OAuth
/// token `llm_oauth_<provider_id>`,Phase 3 Task 1)的 keychain service
/// namespace(2026-10-07;OAuth 2026-10-17 并入):**不分 region /
/// staging**,全 variant 共享。
///
/// 理由:统一模型库 `~/.kaya/model-library.json` 本身全 variant 共享
/// (cn/intl/dev/prod 四 build 读同一文件),条目的 key 若按 variant 隔离,
/// 打开另一 variant 时绑定还在而 key 读不到,agent_model_sync 的收敛会把
/// prod 写入 agent 配置的明文 key 当多余的清掉,切回又自愈 —— 每次换
/// variant 剥/恢复一轮。共享命名空间与库文件的共享语义对齐。OAuth token
/// 是同一库 provider 的凭据(与 api_key 同对象类别),同样共享(路由见
/// secret_tauri::oauth_service)。
///
/// 旧位置(各 variant blob)由 secret_tauri 的读路径**惰性迁移**到本命名
/// 空间。⚠️ 回滚旧版 app 的影响:迁移完成后旧版(只读 variant 命名空间)
/// 表现为这些 key「未配置」,需在 Settings 重录 —— 数据没丢,只是旧版
/// 读不到(与 2026-08-25 blob 合并迁移同型)。
///
/// macOS 2026-10-21 起本 service 同时为统一条目 `vault` 的宿主 service
/// —— 全部 secret(登录令牌 / BYOK key / OAuth / tavily / 渠道凭据)
/// 都收敛进 `com.kaya.byok` / `vault` 单 item(见 secret_tauri「统一
/// 条目 vault」段)。
pub fn byok_keychain_service() -> &'static str {
    "com.kaya.byok"
}

/// variant 域键在统一 vault 内的隔离标签(2026-10-21,spec
/// 2026-10-21-keychain-unified-item-design §4.1):与 [`keychain_service`]
/// 四值一一对应。统一条目(macOS `com.kaya.byok` / `vault`)跨 variant
/// 共享后,variant 级 secret 以 `authv:<tag>:<key>` 前缀做字段级隔离,
/// 功能语义(互不串号、互不覆盖)与 variant service 隔离一致。
pub fn keychain_variant_tag(region: Region, staging: bool) -> &'static str {
    match (region, staging) {
        (Region::Cn, true) => "cn_dev",
        (Region::Cn, false) => "cn",
        (Region::Intl, true) => "intl_dev",
        (Region::Intl, false) => "intl",
    }
}

/// OS scheme:LaunchServices 全系统单一 handler,cn/intl 必须隔离。
pub fn desktop_scheme(region: Region, staging: bool) -> &'static str {
    match (region, staging) {
        (Region::Cn, true) => "kaya-dev",
        (Region::Cn, false) => "kaya",
        (Region::Intl, true) => "kaya-intl-dev",
        (Region::Intl, false) => "kaya-intl",
    }
}

/// 账号服务端 app_id。
pub fn app_id(region: Region) -> &'static str {
    match region {
        Region::Cn => "yunhou-website",
        Region::Intl => "intl-website",
    }
}

/// OAuth provider 默认值(snapshot.provider 字段)。
///
/// CN 固定为 `"wechat"`;Intl 同时支持 `"github"` 与 `"google"`,这里返回
/// 默认兜底值 `"github"`,实际登录/刷新优先采用持久化的登录方式或
/// `/user/identities` 查询结果。
pub fn oauth_provider(region: Region) -> &'static str {
    match region {
        Region::Cn => "wechat",
        Region::Intl => "github",
    }
}

/// 归一化登录 provider:CN 恒为 `"wechat"`;Intl 只放行 `"google"` / `"github"`,
/// 缺失或未知值回退到 `oauth_provider(Region::Intl)`(`"github"`)。
pub fn normalize_auth_provider(region: Region, candidate: Option<&str>) -> &'static str {
    match region {
        Region::Cn => oauth_provider(Region::Cn),
        Region::Intl => match candidate {
            Some("google") => "google",
            Some("github") => "github",
            _ => oauth_provider(Region::Intl),
        },
    }
}

#[cfg(test)]
#[path = "auth_region_staging_test.rs"]
mod staging_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifier_maps_intl_ids_to_intl_and_others_to_cn() {
        assert_eq!(Region::from_identifier("com.kaya.intl"), Region::Intl);
        assert_eq!(Region::from_identifier("com.kaya.intl.dev"), Region::Intl);
        assert_eq!(Region::from_identifier("com.kaya"), Region::Cn);
        assert_eq!(Region::from_identifier("com.kaya.dev"), Region::Cn);
        assert_eq!(Region::from_identifier(""), Region::Cn);
    }

    /// code-review round 修复:staging 判定全矩阵 —— intl staging 标识符
    /// (com.kaya.intl.dev)必须判 staging,否则 boot 连 prod 命名空间。
    #[test]
    fn staging_from_identifier_full_matrix() {
        assert!(
            !staging_from_identifier("com.kaya"),
            "cn prod must be staging=false"
        );
        assert!(
            !staging_from_identifier("com.kaya.intl"),
            "intl prod must be staging=false"
        );
        assert!(
            staging_from_identifier("com.kaya.dev"),
            "cn dev must be staging=true"
        );
        assert!(
            staging_from_identifier("com.kaya.intl.dev"),
            "intl dev must be staging=true"
        );
        assert!(!staging_from_identifier(""));
    }

    #[test]
    fn worktree_dev_identifiers_are_staging_without_changing_prod_matching() {
        assert!(staging_from_identifier("com.kaya.dev.abcdef123456"));
        assert!(staging_from_identifier("com.kaya.intl.dev.abcdef123456"));
        assert_eq!(
            Region::from_identifier("com.kaya.intl.dev.abcdef123456"),
            Region::Intl
        );
        assert_eq!(
            Region::from_identifier("com.kaya.dev.abcdef123456"),
            Region::Cn
        );
        assert!(!staging_from_identifier("com.kaya.devx.abcdef123456"));
        assert!(!staging_from_identifier("com.kaya"));
        assert!(!staging_from_identifier("com.kaya.intl"));
        assert_eq!(
            worktree_profile_id("com.kaya.dev.abcdef123456"),
            Some("abcdef123456")
        );
        assert_eq!(
            worktree_profile_id("com.kaya.intl.dev.abcdef123456"),
            Some("abcdef123456")
        );
        assert_eq!(worktree_profile_id("com.kaya.dev"), None);
        assert_eq!(worktree_profile_id("com.kaya"), None);
        assert_eq!(worktree_profile_id("com.kaya.dev.ABCDEF123456"), None);
    }

    /// 四份 tauri conf 的 identifier → (region, staging, scheme) 一致性锁。
    /// 之前 scheme tripwire 只覆盖 cn 两份 conf,intl conf 的 identifier /
    /// scheme 漂移会静默构建出「cn 前端 + intl identifier」或「intl staging
    /// 连 prod」的组合 —— 登录死路 / 重启登出(见 staging_from_identifier
    /// 注释)。这里把四份 conf 的 identifier、staging、deep-link scheme
    /// 与 region 矩阵对齐锁死。
    macro_rules! conf_identifier_tripwire {
        ($conf:literal, $scheme:literal, $region:expr, $staging:expr) => {{
            let conf: serde_json::Value =
                serde_json::from_str(include_str!($conf)).expect("parse tauri conf");
            let identifier = conf["identifier"].as_str().unwrap_or_default();
            assert_eq!(
                Region::from_identifier(identifier),
                $region,
                "region mapping broken for {} (identifier={identifier})",
                $conf
            );
            assert_eq!(
                staging_from_identifier(identifier),
                $staging,
                "staging mapping broken for {} (identifier={identifier})",
                $conf
            );
            let schemes: Vec<&str> = conf["plugins"]["deep-link"]["desktop"]["schemes"]
                .as_array()
                .map(|a| a.iter().filter_map(|s| s.as_str()).collect())
                .unwrap_or_default();
            assert_eq!(
                schemes,
                vec![$scheme],
                "deep-link schemes broken for {}",
                $conf
            );
        }};
    }

    #[test]
    fn tauri_confs_identifier_region_staging_scheme_consistent() {
        conf_identifier_tripwire!("../tauri.conf.json", "kaya", Region::Cn, false);
        conf_identifier_tripwire!("../tauri.dev.conf.json", "kaya-dev", Region::Cn, true);
        conf_identifier_tripwire!("../tauri.intl.conf.json", "kaya-intl", Region::Intl, false);
        conf_identifier_tripwire!(
            "../tauri.intl.dev.conf.json",
            "kaya-intl-dev",
            Region::Intl,
            true
        );
    }

    #[test]
    fn region_u8_roundtrip() {
        assert_eq!(Region::from_u8(Region::Cn.as_u8()), Region::Cn);
        assert_eq!(Region::from_u8(Region::Intl.as_u8()), Region::Intl);
        assert_eq!(Region::from_u8(2), Region::Cn);
    }

    #[test]
    fn users_base_full_matrix() {
        assert_eq!(
            users_base(Region::Cn, true),
            resolve_origin(
                option_env!("KAYA_STAGING_USERS_BASE"),
                "https://www.yunhouai.com"
            )
        );
        if option_env!("KAYA_STAGING_USERS_BASE").is_none() {
            assert_eq!(users_base(Region::Cn, true), "https://www.yunhouai.com");
        }
        assert_eq!(users_base(Region::Cn, false), "https://www.yunhouai.com");
        assert_eq!(
            users_base(Region::Intl, true),
            resolve_origin(
                option_env!("KAYA_STAGING_INTL_USERS_BASE"),
                "https://api.yhai.dev"
            )
        );
        if option_env!("KAYA_STAGING_INTL_USERS_BASE").is_none() {
            assert_eq!(users_base(Region::Intl, true), "https://api.yhai.dev");
        }
        assert_eq!(users_base(Region::Intl, false), "https://api.yhai.dev");
    }

    #[test]
    fn website_base_full_matrix() {
        assert_eq!(
            website_base(Region::Cn, true),
            resolve_origin(
                option_env!("KAYA_STAGING_WEBSITE_BASE"),
                "https://www.yunhouai.com"
            )
        );
        if option_env!("KAYA_STAGING_WEBSITE_BASE").is_none() {
            assert_eq!(website_base(Region::Cn, true), "https://www.yunhouai.com");
        }
        assert_eq!(website_base(Region::Cn, false), "https://www.yunhouai.com");
        assert_eq!(
            website_base(Region::Intl, true),
            resolve_origin(
                option_env!("KAYA_STAGING_INTL_WEBSITE_BASE"),
                "https://yhai.dev"
            )
        );
        if option_env!("KAYA_STAGING_INTL_WEBSITE_BASE").is_none() {
            assert_eq!(website_base(Region::Intl, true), "https://yhai.dev");
        }
        assert_eq!(website_base(Region::Intl, false), "https://yhai.dev");
    }

    #[test]
    fn keychain_service_full_matrix() {
        assert_eq!(keychain_service(Region::Cn, true), "com.kaya.dev.auth");
        assert_eq!(keychain_service(Region::Cn, false), "com.kaya.auth");
        assert_eq!(
            keychain_service(Region::Intl, true),
            "com.kaya.intl.dev.auth"
        );
        assert_eq!(keychain_service(Region::Intl, false), "com.kaya.intl.auth");
    }

    /// BYOK 共享命名空间(2026-10-07):常量值锁死 + 与全部四个 variant
    /// 命名空间互不相同(撞名会让隔离语义静默失效)。
    #[test]
    fn byok_keychain_service_is_shared_and_distinct() {
        assert_eq!(byok_keychain_service(), "com.kaya.byok");
        for region in [Region::Cn, Region::Intl] {
            for staging in [true, false] {
                assert_ne!(
                    byok_keychain_service(),
                    keychain_service(region, staging),
                    "shared BYOK namespace must differ from variant namespaces"
                );
            }
        }
    }

    #[test]
    fn desktop_scheme_full_matrix() {
        assert_eq!(desktop_scheme(Region::Cn, true), "kaya-dev");
        assert_eq!(desktop_scheme(Region::Cn, false), "kaya");
        assert_eq!(desktop_scheme(Region::Intl, true), "kaya-intl-dev");
        assert_eq!(desktop_scheme(Region::Intl, false), "kaya-intl");
    }

    #[test]
    fn app_id_and_provider_by_region() {
        assert_eq!(app_id(Region::Cn), "yunhou-website");
        assert_eq!(app_id(Region::Intl), "intl-website");
        assert_eq!(oauth_provider(Region::Cn), "wechat");
        assert_eq!(oauth_provider(Region::Intl), "github");
    }

    #[test]
    fn normalize_auth_provider_rules() {
        assert_eq!(normalize_auth_provider(Region::Cn, None), "wechat");
        assert_eq!(
            normalize_auth_provider(Region::Cn, Some("google")),
            "wechat"
        );
        assert_eq!(normalize_auth_provider(Region::Intl, None), "github");
        assert_eq!(
            normalize_auth_provider(Region::Intl, Some("github")),
            "github"
        );
        assert_eq!(
            normalize_auth_provider(Region::Intl, Some("google")),
            "google"
        );
        assert_eq!(
            normalize_auth_provider(Region::Intl, Some("wechat")),
            "github"
        );
        assert_eq!(
            normalize_auth_provider(Region::Intl, Some("unknown")),
            "github"
        );
    }

    #[test]
    fn tauri_confs_product_name_and_binary_name_consistent() {
        for (file, expected_product_name, expect_no_main_binary_name) in [
            ("tauri.conf.json", "kaya", true),
            ("tauri.dev.conf.json", "kaya-dev", true),
            ("tauri.intl.conf.json", "Kaya", true),
            ("tauri.intl.dev.conf.json", "Kaya-dev", true),
        ] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(file);
            let conf: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(&path)
                    .unwrap_or_else(|e| panic!("read {}: {e}", path.display())),
            )
            .unwrap_or_else(|e| panic!("parse {file}: {e}"));
            assert_eq!(
                conf["productName"].as_str(),
                Some(expected_product_name),
                "unexpected productName in {file}"
            );
            if expect_no_main_binary_name {
                assert!(
                    conf.get("mainBinaryName").is_none(),
                    "{file} must not override mainBinaryName"
                );
            }
        }
    }
}
