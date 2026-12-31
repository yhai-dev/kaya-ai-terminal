// 2026-08-10 安全审查 Task 4:BYOK API key 持久化从 localStorage 迁到
// OS keychain(与 OAuth token 同一保护等级)。
//
// 前端 `llm.apiKey` / `searchProviders[].apiKey` 不再写 localStorage
// (store.ts partialize 已剔除),改经这三个命令读写 keychain;
// 内存态行为不变(LLM / 搜索调用仍从内存 store 拿 key)。
//
// key 白名单:前端只能读写本任务需要的两个键 —— 形状规则
// `^[a-z0-9_]{1,64}$` + 显式白名单双重把关,防止前端任意 key 把本命令
// 变成通用 keychain 读写原语(比如读走 auth 的 refresh_token)。
//
// keychain 读写走 spawn_blocking(同 auth_tauri.rs 2026-08-10 perf review
// 的理由:keyring 是 macOS Security framework 同步 API,dev build 签名
// 变化触发 ACL 弹窗时会无限阻塞,不能占 runtime worker)。
//
// service namespace 分两类(2026-10-07 起):
// - **variant 隔离**(auth 的 `keychain_service(region, staging)`):
//   dev(com.kaya.dev.auth)/ prod(com.kaya.auth)隔离与 OAuth token 一致,
//   intl 用 com.kaya.intl.auth / com.kaya.intl.dev.auth。裸 `llm_api_key`、
//   search / channel 凭据走这里。
// - **跨 variant 共享**(`auth_region::byok_keychain_service()` =
//   "com.kaya.byok"):per-entry BYOK key(`llm_api_key_<非空id>`)与
//   OAuth token(`llm_oauth_<provider_id>`,Phase 3 Task 1,2026-10-17
//   主线裁决)。
//   统一模型库 `~/.kaya/model-library.json` 全 variant 共享,key 按 variant
//   隔离会导致打开另一 variant 时绑定还在而 key 读不到,agent_model_sync
//   把 agent 配置里的明文 key 当多余的清掉、切回又自愈(每次换 variant
//   剥/恢复一轮);OAuth token 是同一库 provider 的凭据(与 api_key 同
//   对象类别),隔离会让另一 variant 的 resolve_bearer 读不到。路由判定
//   见 `service_for_key` 与 `oauth_service`。
//   ⚠️ 2026-10-21 起以上 namespace 路由仅 Legacy(Windows)布局适用
//   —— macOS 全部 secret 收敛进统一条目 `com.kaya.byok` / `vault`(见
//   下方「统一条目 vault」段);`service_for_key` / `oauth_service` 只
//   在 Legacy 分支与 macOS 旧条目迁移源探测中使用。
//
// 2026-10-07 惰性迁移:本版之前 per-entry key 也存 variant blob。读路径共享
// 命名空间未命中时回退读 variant blob,命中即迁入共享 blob 并从 variant
// 删除(语义同下方 load_blob_migrating:任何一步失败都不丢 secret;迁移写
// 失败不让 get 返回 Err,下次访问重试;删旧位失败仅留垃圾)。写路径直接写
// 共享命名空间并 best-effort 清 variant 旧位;删路径两个命名空间都删。
// ⚠️ 回滚旧版 app 的影响:迁移完成后旧版(只读 variant 命名空间)表现为
// 这些 per-entry key「未配置」,需在 Settings 重录 —— 数据没丢,只是旧版
// 读不到(与 2026-08-25 blob 合并迁移同型)。
//
// 2026-08-25 存储布局:白名单 secret 从 per-key 条目合并为**单条目
// JSON map**(account = SECRETS_BLOB_ACCOUNT)。macOS Keychain 的 ACL
// 按 item 授权 —— 每个条目各弹一次「允许/始终允许」密码框;dev build
// 的 ad-hoc 签名每次重编都失效,boot 读 llm_api_key +
// search_api_key_tavily(+ 渠道凭据)就是 2~4 次弹窗。合并后 secrets
// 域只访问 1 个 item = 1 次弹窗。refresh_token 保持独立条目(当时的
// 理由:它的 rotate / 401 compare-then-clear 路径复杂,合并会把
// read-modify-write 竞争引进 auth)。
// ⚠️ 上述「refresh_token 独立成条」裁决已于 2026-10-21 作废 —— macOS
// 上 refresh_token / access_token 遗留清理一并并入统一条目 vault(见
// 下方「统一条目 vault(2026-10-21)」段与「auth 登录令牌存储」段:
// compare-then-clear 改为同一把 SECRET_BLOB_LOCK 内 read-compare-write,
// 进程内窗口闭合);此处保留历史沿革。首次访问时 load_blob_migrating 把旧 per-key 条目
// 一次性迁入并删除 —— 弹窗收益从迁移后的**第二次** boot 才体现
// (迁移当次 dev build 会对每个尚存的旧 item 各弹最后一次)。
//
// ⚠️ 单向迁移:迁移完成后旧 per-key 条目已删,用户回滚旧版 app
// (旧版只读 per-key 条目)会表现为 secret 全部「未配置」,需在
// Settings 重录 —— blob 里的数据没丢,只是旧版读不到。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;
use tauri::State;

use kaya_core::oauth::OAuthTokenBundle;

use crate::auth_region::{byok_keychain_service, keychain_service, Region};
use crate::auth_tauri::AuthState;

/// 允许的 secret key 白名单,即 blob JSON 的字段名 —— 前端/渠道仍按
/// 单 key 读写,合并条目只是本模块内部存储实现(2026-08-25 起;
/// 之前 per-key 布局下它们同时是 keychain account 名,迁移逻辑仍会
/// 按 account 名回读旧条目)。
/// searchProviders 结构目前只有 tavily 一种 provider(src/lib/store.ts
/// `SearchProvider.provider: "tavily"` 单 literal),按
/// `search_api_key_<provider>` 命名;未来新增 provider 在此追加常量即可。
///
/// IM channel 凭据(2026-08-21 Task 7):由 Rust 侧 channel_start 按
/// kind 自取(channel_tauri::secret_key_for),不经前端传回。前端
/// src/lib/secrets.ts 的常量覆盖 UI 所需的子集(与本表不是一一对应
/// 关系);新增 channel key 时同步评估前端是否需要对应常量。
/// 2026-09-20 Slack 通道:bot token(xoxb-…)走 secret_key_for 主通道,
/// app-level token(xapp-…,Socket Mode 连接凭证)只在 channel_start 的
/// slack 分支读取(channel_tauri::SLACK_APP_TOKEN_KEY)。
pub(crate) const PROXY_PASSWORD_KEY: &str = "proxy_password";
pub(crate) const PROXY_HTTP_PASSWORD_KEY: &str = "proxy_http_password";
pub(crate) const PROXY_HTTPS_PASSWORD_KEY: &str = "proxy_https_password";
pub(crate) const PROXY_SOCKS5_PASSWORD_KEY: &str = "proxy_socks5_password";

pub(crate) const ALLOWED_SECRET_KEYS: [&str; 10] = [
    "llm_api_key",
    "search_api_key_tavily",
    "channel_feishu_app_secret",
    "channel_wecom_secret",
    "channel_slack_bot_token",
    "channel_slack_app_token",
    PROXY_PASSWORD_KEY,
    PROXY_HTTP_PASSWORD_KEY,
    PROXY_HTTPS_PASSWORD_KEY,
    PROXY_SOCKS5_PASSWORD_KEY,
];

/// 合并条目的 account 名。⚠️ 不得进入 ALLOWED_SECRET_KEYS —— 前端只能
/// 按白名单 key 逐键读写,不能整份读走 blob(下方测试锁死)。
const SECRETS_BLOB_ACCOUNT: &str = "secrets";

/// blob 的 read-modify-write 进程内串行化:set/delete/迁移写都先读回
/// 整份 map 再写回,并发命令不加锁会互相覆盖。
static SECRET_BLOB_LOCK: Mutex<()> = Mutex::new(());

fn blob_lock() -> std::sync::MutexGuard<'static, ()> {
    // poison 不向外传:锁内只做内存 map 操作与 keychain I/O,panic 后
    // map 本体不在锁外共享,状态仍一致。
    SECRET_BLOB_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Apple Silicon 供应商端点绑定与一次性回填水位的 vault 内部键前缀。
/// 通用 IPC 与内部 `secret_{get,set,delete}_sync` / `_with` 一律拒收 `llm_api_key_:*`，
/// 仅 `ProviderVault` 独占读写该族槽位。
const ENDPOINT_BINDING_KEY_PREFIX: &str = "llm_api_key_:";
const ENDPOINT_BINDING_ENTRY_PREFIX: &str = "llm_api_key_:endpoint_v1:";
const ENDPOINT_BINDING_BACKFILL_WATERMARK_KEY: &str = "llm_api_key_:endpoint_v1:backfill_done";
const ENDPOINT_BINDING_BACKFILL_WATERMARK_VALUE: &str = "1";
const ENDPOINT_BINDING_RESERVED_ERR: &str = "secret key reserved for internal endpoint binding";

/// per-profile BYOK key 判定(2026-08-29 模型一级公民):
/// `llm_api_key_` + 非空且不含冒号的 profileId(profileId 形态 "m_"+8hex /
/// "p_"+8hex;排除冒号避免命中内部端点绑定槽 `llm_api_key_:*`)。
/// ⚠️ 与 src/lib/secrets.ts 的 llmApiKeyName 一一对应。
fn is_llm_profile_key(key: &str) -> bool {
    key.strip_prefix("llm_api_key_")
        .is_some_and(|s| !s.is_empty() && !s.contains(':'))
}

/// 合法的端点绑定 / 回填水位 vault 键判定：仅放行完成水位或
/// `llm_api_key_:endpoint_v1:<valid_provider_id>`，滤除畸形 `llm_api_key_:*` 垃圾键。
fn is_endpoint_binding_vault_key(key: &str) -> bool {
    key == ENDPOINT_BINDING_BACKFILL_WATERMARK_KEY
        || key
            .strip_prefix(ENDPOINT_BINDING_ENTRY_PREFIX)
            .is_some_and(crate::model_library::is_valid_provider_id)
}

fn is_proxy_secret_key(key: &str) -> bool {
    [
        PROXY_PASSWORD_KEY,
        PROXY_HTTP_PASSWORD_KEY,
        PROXY_HTTPS_PASSWORD_KEY,
        PROXY_SOCKS5_PASSWORD_KEY,
    ]
    .contains(&key)
}

/// 与全 variant 共享配置绑定的凭据也使用共享存储域。
fn is_shared_secret_key(key: &str) -> bool {
    is_llm_profile_key(key) || is_proxy_secret_key(key)
}

/// key → keychain service 路由(2026-10-07,纯函数):per-entry BYOK
/// key(`llm_api_key_<非空id>`)与四个代理密码槽位（[`is_shared_secret_key`]）
/// 走跨 variant 共享命名空间
/// (统一模型库 / proxy.json 全 variant 共享,key 随之);裸 `llm_api_key`
/// 与其余白名单 key(search / channel 凭据)维持 variant 隔离不变 ——
/// 它们是 variant 级登录/配置语义,不该跨 dev/prod/intl 串号。
fn service_for_key(key: &str, region: Region, staging: bool) -> &'static str {
    if is_shared_secret_key(key) {
        byok_keychain_service()
    } else {
        keychain_service(region, staging)
    }
}

/// profile key 读决策(2026-10-07,纯函数):共享命名空间优先;共享未命中
/// 回退 variant 命名空间(本版之前的存放处);variant 命中时需要惰性迁移
/// (写共享 + 删 variant,返回值的 bool = migrate)。共享命中时**不读**
/// variant —— 即使 variant 还留着迁移失败的残值,共享侧已是权威。
fn profile_read_decision(
    shared: Option<String>,
    variant: Option<String>,
) -> (Option<String>, bool) {
    match (shared, variant) {
        (Some(v), _) => (Some(v), false),
        (None, Some(v)) => (Some(v), true),
        (None, None) => (None, false),
    }
}

/// key 校验:`^[a-z0-9_]{1,64}$` 形状 + 白名单。手写字符检查,不引 regex。
/// pub(crate):channel_tauri.rs 的测试锁「channel secret 映射产物一定在
/// 白名单内」这半边契约(命令路径仍走 secret_get / secret_set 内部校验)。
///
/// ⚠️ `llm_oauth_*`(Phase 3 OAuth token 域)显式拒收:形状虽然合法,
/// 但 token 只经内部 API(oauth_token_*_sync)存取,通用 IPC 绝不读写
/// 该域(下方测试锁死;白名单检查本就拦下,这里是显式语义 + 防将来
/// 误加前缀放行规则)。
pub(crate) fn validate_secret_key(key: &str) -> Result<(), String> {
    let valid_shape = !key.is_empty()
        && key.len() <= 64
        && key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !valid_shape {
        return Err(format!(
            "secret key must match ^[a-z0-9_]{{1,64}}$: {key:?}"
        ));
    }
    if key.starts_with(OAUTH_KEY_PREFIX) {
        return Err(format!(
            "secret key reserved for OAuth token storage: {key:?}"
        ));
    }
    if !ALLOWED_SECRET_KEYS.contains(&key) && !is_llm_profile_key(key) {
        return Err(format!("secret key not in whitelist: {key:?}"));
    }
    Ok(())
}

#[derive(Default)]
struct DevProfileNamespace {
    staging: bool,
    profile: Option<String>,
}

static DEV_PROFILE_NAMESPACE: OnceLock<RwLock<DevProfileNamespace>> = OnceLock::new();

fn dev_profile_namespace() -> &'static RwLock<DevProfileNamespace> {
    DEV_PROFILE_NAMESPACE.get_or_init(|| RwLock::new(DevProfileNamespace::default()))
}

pub(crate) fn configure_dev_profile_for_identifier(identifier: &str) {
    let staging = crate::auth_region::staging_from_identifier(identifier);
    let profile = crate::auth_region::worktree_profile_id(identifier).map(str::to_string);
    if let Ok(env_profile) = std::env::var("KAYA_DEV_PROFILE_ID") {
        if profile.as_deref() != Some(env_profile.as_str()) {
            eprintln!("[vault] dev profile env 与 identifier 不一致,以 identifier 为准");
        }
    }
    let mut current = dev_profile_namespace().write().unwrap();
    current.staging = staging;
    current.profile = profile;
}

/// isolated_test 身份闸只读快照:(worktree profile id, staging)。
pub(crate) fn dev_profile_snapshot() -> (Option<String>, bool) {
    let current = dev_profile_namespace().read().unwrap();
    (current.profile.clone(), current.staging)
}

fn dev_profile_service_for(service: &str, profile: Option<&str>, staging: bool) -> String {
    if !staging {
        return service.to_string();
    }
    let Some(profile) = profile.filter(|value| {
        value.len() == 12
            && value
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    }) else {
        return service.to_string();
    };
    match service {
        "com.kaya.byok" => format!("com.kaya.byok.dev.{profile}"),
        "com.kaya.dev.auth" => format!("com.kaya.dev.auth.{profile}"),
        "com.kaya.intl.dev.auth" => format!("com.kaya.intl.dev.auth.{profile}"),
        _ => service.to_string(),
    }
}

fn is_provider_api_key(key: &str) -> bool {
    key.strip_prefix("llm_api_key_")
        .is_some_and(|id| id.starts_with("p_"))
}

/// 通用 IPC 的额外隔离:代理密码只能由 proxy command 在 Rust 内读写,
/// 既不能回显给前端,也不能绕过 proxy 保存事务。
fn validate_public_secret_key(key: &str) -> Result<(), String> {
    validate_secret_key(key)?;
    if is_proxy_secret_key(key) {
        return Err("secret key reserved for proxy configuration".into());
    }
    Ok(())
}

/// 通用 IPC 写/删的额外隔离:v2 供应商键(`llm_api_key_p_*`)必须经
/// `model_library` 事务同步维护密钥与 `endpoint_v1` 绑定，禁止通用
/// `secret_set` / `secret_delete` 绕过绑定写入或单边删除。
fn validate_public_secret_write_key(key: &str) -> Result<(), String> {
    validate_public_secret_key(key)?;
    if is_provider_api_key(key) {
        return Err("secret key reserved for model library transactions".into());
    }
    Ok(())
}

fn keychain_entry(service: &str, account: &str) -> Result<keyring::Entry, String> {
    let (staging, profile) = {
        let current = dev_profile_namespace().read().unwrap();
        (current.staging, current.profile.clone())
    };
    let service = dev_profile_service_for(service, profile.as_deref(), staging);
    keyring::Entry::new(&service, account).map_err(|e| format!("keychain entry ({account}): {e}"))
}

// ---------------------------------------------------------------------------
// 统一条目 vault(2026-10-21,spec 2026-10-21-keychain-unified-item-design)
// ---------------------------------------------------------------------------
//
// macOS Keychain 的 ACL 按 item 授权 —— 每个 item 各弹一次「始终允许」。
// 2026-10-21 前 boot 访问 3 个 item(variant 的 refresh_token / variant 的
// secrets blob / 共享 BYOK blob,OAuth 用户另有 llm_oauth_* 独立条目)= 3+
// 次密码框,且 release 未签名导致授权随每次 app 更新失效。统一条目把全部
// secret 收敛进 `com.kaya.byok` / `vault` 一个 item = 至多 1 次弹窗。
//
// account 不复用 `secrets`(spec §4.1 修订):① release ad-hoc 签名下旧
// item 的授权反正随更新失效,复用零收益;② 旧版二进制的 parse_blob 会
// filter 丢弃不认识的新键族,随后 RMW 回写 `secrets` 会抹掉登录态 /
// OAuth token —— 多 worktree 的 stale dev build 是现实场景,新 account
// 旧代码根本不碰。vault 由本版本自建,创建者自动进 ACL,创建不弹窗。

/// keychain 最小面(与 `OAuthKeychain` 同型,2026-10-21):真实实现走
/// keyring;测试注入内存 fake 覆盖 vault 读写 / 迁移编排(真实 keyring 在
/// CI / headless 不可用,见 tests 模块尾注)。
pub(crate) trait SecretsBackend {
    /// None仅供内存fake;生产必须提供受保护的跨进程锁根。
    fn vault_lock_root(&self) -> Result<Option<std::path::PathBuf>, String>;
    fn get(&self, service: &str, account: &str) -> Result<Option<String>, String>;
    fn set(&self, service: &str, account: &str, value: &str) -> Result<(), String>;
    fn delete(&self, service: &str, account: &str) -> Result<(), String>;
}

/// 生产实现:keyring 直通;NoEntry 归一为 Ok(None),delete 幂等(NoEntry
/// 不算失败,同 clear_tokens 语义)。
pub(crate) struct KeyringSecretsBackend;

impl SecretsBackend for KeyringSecretsBackend {
    fn vault_lock_root(&self) -> Result<Option<std::path::PathBuf>, String> {
        kaya_core::data_root::kaya_root()
            .map(|p| Some(p.join("vault-locks")))
            .ok_or_else(|| "keychain_vault_lock_unavailable".into())
    }
    fn get(&self, service: &str, account: &str) -> Result<Option<String>, String> {
        match keychain_entry(service, account)?.get_password() {
            Ok(v) => Ok(Some(v)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(format!("keychain get {account}: {e}")),
        }
    }

    fn set(&self, service: &str, account: &str, value: &str) -> Result<(), String> {
        keychain_entry(service, account)?
            .set_password(value)
            .map_err(|e| format!("keychain set {account}: {e}"))
    }

    fn delete(&self, service: &str, account: &str) -> Result<(), String> {
        match keychain_entry(service, account)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(format!("keychain delete {account}: {e}")),
        }
    }
}

/// 存储布局(2026-10-21):macOS / Linux 统一单条目(vault);Windows 维持
/// Legacy(variant blob + 共享 BYOK blob + OAuth 分代 item)—— 凭据管理器
/// 无授权弹窗,统一无 UX 收益,且 CRED 2560B 上限下 refresh_token / OAuth
/// 包并入 blob 需引入字段值级分片新机制,不为不存在的问题承担 blob 撕裂
/// 风险(spec §5)。显式参数模式同 `OAuthStorageMode`:测试在 macOS host
/// 上覆盖 Legacy 分支。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlobLayout {
    Legacy,
    Unified,
}

pub(crate) fn blob_layout() -> BlobLayout {
    if cfg!(windows) {
        BlobLayout::Legacy
    } else {
        BlobLayout::Unified
    }
}

/// 统一条目 account(service = `com.kaya.byok`,见段头注释)。
const VAULT_ACCOUNT: &str = "vault";

/// variant 域键前缀 `authv:<tag>:<key>`:IPC 形状闸(`^[a-z0-9_]{1,64}$`)
/// 天然拒收含冒号的键,前端永远无法经 `secret_get/set/delete` 读写该族
/// (有测试锁死)。
const VARIANT_KEY_PREFIX: &str = "authv:";

/// variant 域标签集合:与 `auth_region::keychain_variant_tag` 的四值一一
/// 对应。下方测试锁「四个 (region, staging) 组合的 tag 都在本表里」——
/// 将来加第五个 variant 时忘了同步会直接红。
const VARIANT_TAGS: [&str; 4] = ["cn", "cn_dev", "intl", "intl_dev"];

/// variant 域键的合法**逻辑键后缀**:白名单 secret 键(`validate_secret_key`
/// 放行的那批)+ auth 的 `refresh_token`(由 `auth_token_store` 直接写入,
/// 不经 `validate_secret_key`,故必须单独列出)。
fn is_variant_logical_key(key: &str) -> bool {
    ALLOWED_SECRET_KEYS.contains(&key) || key == LEGACY_AUTH_REFRESH_ACCOUNT
}

/// `authv:<tag>:<key>` 形态校验(2026-10-22 #124)。
///
/// 早先对 `authv:` 整族放行:手工塞进 vault 的 `authv:junk:x` 会**永久
/// 滞留**(没有任何读点能读到它,写路径又是整 map 回写、不会顺手清掉)。
/// 无安全后果(前端形状闸拒冒号),但是无界垃圾。收紧到「合法 tag +
/// 白名单 / refresh 后缀」:现有合法键全部照过,垃圾字段下次解析即被滤除。
fn is_variant_vault_key(key: &str) -> bool {
    let Some(rest) = key.strip_prefix(VARIANT_KEY_PREFIX) else {
        return false;
    };
    let Some((tag, logical)) = rest.split_once(':') else {
        return false;
    };
    VARIANT_TAGS.contains(&tag) && is_variant_logical_key(logical)
}

/// vault 键族判定:[`is_shared_secret_key`]（per-entry BYOK 与四个代理密码槽位）/
/// [`is_endpoint_binding_vault_key`]（供应商端点绑定与回填水位）/
/// OAuth 逻辑键 / variant
/// 域前缀键(形态校验见 [`is_variant_vault_key`])。裸白名单键不是 vault
/// 键(它们在 vault 里必须带 variant 前缀)—— 防止旧 blob 字段被误当
/// vault 键读出。
fn is_vault_key(key: &str) -> bool {
    is_shared_secret_key(key)
        || is_endpoint_binding_vault_key(key)
        || key.starts_with(OAUTH_KEY_PREFIX)
        || is_variant_vault_key(key)
}

/// vault JSON 解析:只保留三族键(其余视同手工塞入的垃圾丢弃,与
/// `parse_blob` 同口径);坏 JSON / 非 string 值报错。
const VAULT_SCHEMA_KEY: &str = "__kaya_vault_schema";
const VAULT_SCHEMA: &str = "1";
const VAULT_SCHEMA_UNSUPPORTED: &str = "keychain_vault_schema_unsupported";

fn parse_vault(raw: &str) -> Result<HashMap<String, String>, String> {
    // 先检查元数据类型,不能让非字符串版本被当成普通损坏自愈。
    let value: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("keychain vault 解析失败: {e}"))?;
    if let Some(schema) = value.get(VAULT_SCHEMA_KEY) {
        if schema.as_str() != Some(VAULT_SCHEMA) {
            return Err(VAULT_SCHEMA_UNSUPPORTED.to_string());
        }
    }
    let map: HashMap<String, String> =
        serde_json::from_value(value).map_err(|e| format!("keychain vault 解析失败: {e}"))?;
    Ok(map.into_iter().filter(|(k, _)| is_vault_key(k)).collect())
}

/// 逻辑键 → vault 存储键(纯函数):[`is_shared_secret_key`] 的 BYOK 与四个代理密码槽位
/// 原样(全局族,与统一模型库 / proxy.json 全 variant 共享的语义对齐);
/// 其余键(白名单 search/channel / 裸 llm_api_key / auth 的 refresh_token)
/// 归本 variant 前缀。
fn vault_storage_key(region: Region, staging: bool, key: &str) -> String {
    if is_shared_secret_key(key) {
        key.to_string()
    } else {
        format!(
            "{VARIANT_KEY_PREFIX}{}:{key}",
            crate::auth_region::keychain_variant_tag(region, staging)
        )
    }
}

fn proxy_variant_vault_key(tag: &str) -> String {
    // 只有旧单端点 proxy_password 曾使用 variant 副本；高级三槽位无需此迁移。
    format!("{VARIANT_KEY_PREFIX}{tag}:{PROXY_PASSWORD_KEY}")
}

fn remove_proxy_variant_vault_copies(map: &mut HashMap<String, String>) {
    for tag in VARIANT_TAGS {
        map.remove(&proxy_variant_vault_key(tag));
    }
}

fn has_no_proxy_variant_vault_copies(map: &HashMap<String, String>) -> bool {
    VARIANT_TAGS
        .iter()
        .all(|tag| !map.contains_key(&proxy_variant_vault_key(tag)))
}

/// c4a4de71 曾按当前 variant 写 proxy password；共享配置需要回退检查全部
/// 旧 variant，而不是只查本次启动的 region/staging。
fn all_variant_services() -> [&'static str; 4] {
    [
        keychain_service(Region::Cn, false),
        keychain_service(Region::Cn, true),
        keychain_service(Region::Intl, false),
        keychain_service(Region::Intl, true),
    ]
}

/// 旧版 auth 登录令牌 account 名(迁移源;语义史见 auth_tauri.rs
/// round-137/138 注释 —— 2026-08-04 起只写 refresh_token,access_token
/// 无读点只清遗留)。新布局下这两个名字只出现在迁移代码里。
const LEGACY_AUTH_REFRESH_ACCOUNT: &str = "refresh_token";
const LEGACY_AUTH_ACCESS_ACCOUNT: &str = "access_token";

/// 进程内「统一迁移已净空」标记(key = variant tag):全部迁移源 NoEntry
/// (全新安装或迁移完成)后置位,本进程不再重复探测 —— 每个 NoEntry 探测
/// 是一次 securityd IPC,boot 期间 vault 会被读多次。迁移写失败 / 旧源
/// 解析失败不置位,下次访问重试。
/// ⚠️ 置位需佐证(2026-10-22 四轮 review Important #1):纯「全 absent」
/// 探测**首轮不置位**,见 `UNIFIED_FIRST_ABSENT_PROBE` 注释。
/// (LazyLock:HashSet::new 依赖 RandomState,不可 const 构造;.lock()
/// 经 Deref 直达内部 Mutex,用法与 Mutex 静态一致。)
static UNIFIED_MIGRATION_CLEAR: std::sync::LazyLock<Mutex<HashSet<&'static str>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashSet::new()));

/// 进程内「legacy refresh_token 源最近一次迁移探测 unreadable」标记
/// (key = variant tag,与净空标记同风格):迁移读该条目 Err(典型:用户
/// 对旧 item 的 ACL 弹窗点「拒绝」)时置位,读成功(含 NoEntry)时摘除。
/// `auth_token_load` 据此区分「真未登录」(vault 无 token 且旧源可读、已
/// 迁空 → Ok(None))与「旧源暂不可读」(Err —— auth_tauri 映射
/// NoStorageAccess 走临时故障重试分支,不误判 NoEntry 登出;2026-10-22
/// 三轮 review I-1 修复)。进程内状态,跨 boot 重新探测;只覆盖 auth 读
/// 路径,BYOK 侧(secret_get)维持「unreadable 表现为未配置」不变。
static UNIFIED_REFRESH_UNREADABLE: std::sync::LazyLock<Mutex<HashSet<&'static str>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashSet::new()));

/// 本 variant 的 legacy refresh_token 源最近一次迁移探测是否 unreadable。
fn unified_refresh_unreadable(tag: &'static str) -> bool {
    UNIFIED_REFRESH_UNREADABLE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(tag)
}

/// 净空标记置位的最小佐证间隔(2026-10-22 四轮 review Important #1):
/// 纯「全部迁移源 absent」的探测**首轮只记录、不置位**,第二轮干净全
/// absent 且距首轮 ≥ 本间隔才置位。
///
/// 背景:updater 原地替换 .app 自动重启后,Gatekeeper/syspolicyd 评估新
/// 二进制身份的窗口(实测启动后 ~4s,见 auth_tauri.rs
/// `NO_ENTRY_CONFIRM_DELAYS_MS` 事故注释)内,keychain 读对**已存在**的
/// 条目瞬时返回 errSecItemNotFound。若单次全 absent 探测即锁存净空标记,
/// 该瞬时 miss 被固化成进程级失明:auth 的 `confirm_no_entry` 重读只读
/// 恒空 vault(旧条目不再被探测)→ NoEntry 落定误登出;BYOK / 渠道凭据
/// / OAuth 包同会话表现为「未配置」直到重启。两轮制下,confirm 的 +1s
/// 重读触发第二次探测:窗口已关 → 旧源读成功、正常折叠(auth 走
/// Recovered,不误登出);窗口仍在 → 距首轮仅 ~1s < 2s,仍不锁存。
///
/// 间隔取 2s 的理由:confirm 重读点在 +1s / +4s(`NO_ENTRY_CONFIRM_DELAYS_MS`
/// = [1000, 3000] 是 sleep-then-read 的**累积**语义,第二读落在 +1s+3s),
/// 2s 让 +1s 轮不误锁存;+4s 轮(距首轮 ≥2s)允许置位 —— 彼时改动前
/// confirm 耗尽同样按 NoEntry 落定登出,行为对齐,不算新增损失。
/// **残留窗口(如实声明)**:窗口持续超过「首轮探测 + 2s」时仍会锁存。
/// 与旧版相比的差别必须说清(2026-10-22 #124):旧版窗口过后**下一次访问**
/// 就会重新探测(自愈);两轮制下净空标记一旦置位,本进程对该 variant 的
/// vault 读恒走「已净空」路径 —— BYOK / OAuth 在本进程内表现为「未配置」
/// **直到重启**,自愈只发生在**新进程**(下次启动重新探测,旧源仍在则
/// 正常折叠)。这个残留窗口的代价是有意接受的(只为省 boot 期的
/// securityd IPC);观察到真实旧条目(可读的空 blob / 任何可折叠内容)
/// 的探测是读路径可信的佐证,不受两轮制限制,删除成功即直接置位;纯全
/// absent 的 fresh install 则在首个「距首轮 ≥ 本间隔」的干净探测置位
/// (boot 跨度与 confirm 链必然触发多轮,锁存在 boot 期间落定),性能收益
/// 保留。
static UNIFIED_FIRST_ABSENT_PROBE: std::sync::LazyLock<Mutex<HashMap<&'static str, Instant>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// 两轮制置位的最小间隔(见 `UNIFIED_FIRST_ABSENT_PROBE` 注释)。
const UNIFIED_CLEAR_LATCH_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

#[cfg(test)]
fn reset_unified_migration_clear_for_test(tag: &'static str) {
    UNIFIED_MIGRATION_CLEAR
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(tag);
    // 同一把迁移状态,一并复位防跨测试泄漏(同一 tag 的用例串行复用)。
    UNIFIED_REFRESH_UNREADABLE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(tag);
    UNIFIED_FIRST_ABSENT_PROBE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(tag);
}

/// 测试辅助:把首轮全 absent 时间戳回填到窗口之外,等价于「首轮探测
/// 发生在 60s 前」—— 下一次干净全 absent 探测即满足置位间隔。
#[cfg(test)]
fn mark_first_absent_probe_stale_for_test(tag: &'static str) {
    UNIFIED_FIRST_ABSENT_PROBE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(tag, Instant::now() - std::time::Duration::from_secs(60));
}

/// 迁移删 blob 条目失败的剥离兜底(2026-10-22 二审 Important 1 治本):
/// 重读残留 blob,把本次已折叠的键剥掉后重写 —— 已折叠值留在残留里的话,
/// 用户之后删除该 key(vault 字段移除)时,下次 boot(净空标记未置位)
/// 迁移会把残留值 or_insert 回 vault,已删 secret 跨 boot 复活;剥空即
/// 消除复活面,残留空条目由下次访问的 nothing_to_fold 分支兜底删除。
/// 重读而非拿首轮读到的 map 覆写:并发写入(如并跑的旧版进程)落在重读
/// **之前**的新增键得以保留,只剥本次确已折叠进 vault 的键。如实声明:
/// 落在重读 → 重写窗口内的并发新增仍被 last-writer-wins 覆盖丢失 ——
/// keychain 无 CAS,该窗口属已接受的「跨进程 TOCTOU」裁决(2026-10-22
/// 三轮 review M-1 修正此前「新增的键保留」的 overclaim)。重写失败上抛,
/// 调用方按 delete_failed 处理(不置净空标记,下次重试)。
/// **调用方必须已持有 `SECRET_BLOB_LOCK`**(经 `blob_lock()`)。
fn strip_folded_legacy_blob(
    be: &dyn SecretsBackend,
    service: &str,
    folded: &[String],
) -> Result<(), String> {
    let Some(raw) = be.get(service, SECRETS_BLOB_ACCOUNT)? else {
        // 并发已被删:无残留可剥,视为成功。
        return Ok(());
    };
    let mut map = parse_blob(&raw)?;
    for k in folded {
        map.remove(k);
    }
    be.set(service, SECRETS_BLOB_ACCOUNT, &serialize_blob(&map))
}

/// 统一迁移(2026-10-21,仅 Unified 布局):把本 variant 的旧 keychain 域
/// 一次性折叠进 vault 并删除旧条目。迁移源(macOS 恒单条目,无分片):
///   1. `<variant>.auth` / `secrets`      —— 通用 secrets blob
///   2. `<variant>.auth` / `refresh_token` —— 登录令牌
///   3. `<variant>.auth` / `access_token`  —— 2026-08-04 起无读点,只删不读
///   4. `<variant>.auth` / 6 个白名单同名 account —— 2026-08-25 前 per-key 布局
///   5. `com.kaya.byok` / `secrets`        —— BYOK 共享 blob
///
/// (OAuth `llm_oauth_*` 独立条目不在此枚举 —— secret 层拿不到 provider
/// 清单,由 `VaultOAuthKeychain` 读路径按 provider 惰性迁移,见 Task 5。)
///
/// 合并语义照 `load_blob_migrating`:vault 已有权威值的键只删旧条目、不
/// 回读覆盖;任何一步失败都不丢 secret —— 迁移写失败上抛(调用方按
/// keychain 故障处理),旧条目原样保留,下次访问重试。
/// 旧源读 Err / JSON 解析失败 / per-key 读 Err:跳过该源、**不删它**、
/// 不置净空标记(下次重试),其余源照常折叠(2026-10-22 review 修复:
/// 分源记录 unreadable,尾部删除循环跳过对应失败源,聚合 unreadable 时
/// per-key 删除整组跳过;2026-10-22 终审 Important 1:旧源**读 Err**
/// 同样容错 —— 用户对旧 item 的 ACL 弹窗点「拒绝」不该拖垮 vault 自身
/// 的读写;keychain 整体故障会由 vault 自身的读(下方 `?`)上抛,容错
/// 旧源不会掩盖真故障)。
/// 净空标记置位另以「纳入删除列表的旧条目全部删除成功」为前提
/// (2026-10-22 终审 Important 2a):删失败的源记 delete_failed 不置标记,
/// 下次访问重试删除 —— 否则残留的 legacy 值会在用户删除该 key 后被下次
/// 迁移 or_insert 回 vault 复活(已删 secret 回魂 / 死 token 重放)。
/// 纯「全部迁移源 absent」的探测另走两轮制置位(2026-10-22 四轮 review
/// Important #1):首轮只记录不置位,防 updater 重启后 Gatekeeper 评估
/// 窗口的瞬时 errSecItemNotFound 被锁存成进程级失明(架空 auth 的
/// confirm_no_entry 重读恢复),语义与残留窗口见
/// `UNIFIED_FIRST_ABSENT_PROBE` 注释。
/// blob 条目删除失败另有剥离兜底(2026-10-22 二审 Important 1),见
/// `strip_folded_legacy_blob` 与尾部删除段注释。
/// **调用方必须已持有 `SECRET_BLOB_LOCK`**(经 `blob_lock()`)。
#[cfg(test)]
fn ensure_unified_migration_with(
    be: &dyn SecretsBackend,
    region: Region,
    staging: bool,
) -> Result<(), String> {
    let tx = VaultTransaction::begin(be)?;
    ensure_unified_migration_locked(&tx, region, staging)
}

fn ensure_unified_migration_locked(
    tx: &VaultTransaction<'_>,
    region: Region,
    staging: bool,
) -> Result<(), String> {
    let be = tx.be;
    let tag = crate::auth_region::keychain_variant_tag(region, staging);
    {
        let done = UNIFIED_MIGRATION_CLEAR
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if done.contains(tag) {
            return Ok(());
        }
    }
    // 未知版本时连旧源清理也禁止;不要先删无读点条目再发现vault不可写。
    if let Some(raw) = be.get(byok_keychain_service(), VAULT_ACCOUNT)? {
        if let Err(e) = parse_vault(&raw) {
            if e == VAULT_SCHEMA_UNSUPPORTED {
                return Err(e);
            }
        }
    }
    let variant = keychain_service(region, staging);
    let shared = byok_keychain_service();

    // 旧 variant 域的裸逻辑键 → 值(blob 字段 + per-key 遗留,同
    // load_blob_migrating 的收集面)。
    let mut legacy_variant: HashMap<String, String> = HashMap::new();
    // 分源 unreadable:读/解析失败的源尾部不删(删了 = 其中值可能永久
    // 丢失),且聚合任一失败即不置净空标记(下次访问重试)。
    let mut variant_blob_unreadable = false;
    let mut shared_blob_unreadable = false;
    let mut refresh_unreadable = false;
    let mut per_key_unreadable = false;
    // 可读且解析成功的 blob 存在性(nothing_to_fold 分支删除已知空 blob
    // 用,2026-10-22 终审 Minor 2)。
    let mut variant_blob_present = false;
    let mut shared_blob_present = false;
    // 各 blob 本次折叠的键清单(尾部删除失败时剥字段重写用,见
    // `strip_folded_legacy_blob`)。
    let mut variant_blob_folded: Vec<String> = Vec::new();
    let mut shared_blob_folded: Vec<String> = Vec::new();
    match be.get(variant, SECRETS_BLOB_ACCOUNT) {
        Ok(Some(raw)) => match parse_blob(&raw) {
            Ok(map) => {
                variant_blob_present = true;
                variant_blob_folded = map.keys().cloned().collect();
                legacy_variant.extend(map);
            }
            Err(e) => {
                variant_blob_unreadable = true;
                eprintln!("[vault] legacy variant blob 解析失败,跳过该源(下次重试): {e}");
            }
        },
        Ok(None) => {}
        Err(e) => {
            variant_blob_unreadable = true;
            eprintln!("[vault] legacy variant blob 读失败,跳过该源(下次重试): {e}");
        }
    }
    for &key in ALLOWED_SECRET_KEYS.iter() {
        if legacy_variant.contains_key(key) {
            continue;
        }
        match be.get(variant, key) {
            Ok(Some(v)) => {
                legacy_variant.insert(key.to_string(), v);
            }
            Ok(None) => {}
            Err(e) => {
                per_key_unreadable = true;
                eprintln!("[vault] legacy per-key read {key} skipped: {e}");
            }
        }
    }
    let mut legacy_shared: HashMap<String, String> = HashMap::new();
    match be.get(shared, SECRETS_BLOB_ACCOUNT) {
        Ok(Some(raw)) => match parse_blob(&raw) {
            Ok(map) => {
                shared_blob_present = true;
                shared_blob_folded = map.keys().cloned().collect();
                legacy_shared = map;
            }
            Err(e) => {
                shared_blob_unreadable = true;
                eprintln!("[vault] legacy shared blob 解析失败,跳过该源(下次重试): {e}");
            }
        },
        Ok(None) => {}
        Err(e) => {
            shared_blob_unreadable = true;
            eprintln!("[vault] legacy shared blob 读失败,跳过该源(下次重试): {e}");
        }
    }
    let legacy_refresh = match be.get(variant, LEGACY_AUTH_REFRESH_ACCOUNT) {
        Ok(v) => {
            // 读成功(含 NoEntry):摘除 unreadable 标记(见
            // UNIFIED_REFRESH_UNREADABLE 段注释)。
            UNIFIED_REFRESH_UNREADABLE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(tag);
            v
        }
        Err(e) => {
            refresh_unreadable = true;
            // 置位 unreadable 标记:auth_token_load 在 vault 无 token 时
            // 据此返回 Err(临时故障)而非 Ok(None)(误判登出)。
            UNIFIED_REFRESH_UNREADABLE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(tag);
            eprintln!("[vault] legacy refresh_token 读失败,跳过该源(下次重试): {e}");
            None
        }
    };
    let source_unreadable = variant_blob_unreadable
        || shared_blob_unreadable
        || refresh_unreadable
        || per_key_unreadable;

    let nothing_to_fold =
        legacy_variant.is_empty() && legacy_shared.is_empty() && legacy_refresh.is_none();
    if nothing_to_fold {
        // 已读成功且内容已知为空的 legacy blob 一并删除(2026-10-22 终审
        // Minor 2:残留空 item 会被每个新进程重读 —— 净空标记是进程内的,
        // ACL 未授权时每次 boot 为一个垃圾 item 白弹一次);access_token
        // 只删(2026-08-04 起无读点)。本分支无折叠写,清已知为空 / 无读点
        // 的遗留安全。删除失败不置净空标记(下次访问重试,同 Important 2a)。
        let mut delete_failed = false;
        for (service, account, attempted) in [
            (variant, SECRETS_BLOB_ACCOUNT, variant_blob_present),
            (shared, SECRETS_BLOB_ACCOUNT, shared_blob_present),
            (variant, LEGACY_AUTH_ACCESS_ACCOUNT, true),
        ] {
            if attempted {
                if let Err(e) = be.delete(service, account) {
                    delete_failed = true;
                    eprintln!("[vault] legacy delete {account} failed (retry next access): {e}");
                }
            }
        }
        if !source_unreadable && !delete_failed {
            // 置位佐证(2026-10-22 四轮 review Important #1):本轮真实读
            // 到过旧条目(空 blob)= 读路径可信,立即置位;纯全 absent
            // 走两轮制 —— 首轮记录时间戳不置位(防 Gatekeeper 瞬时
            // NoEntry 窗口锁存,见 UNIFIED_FIRST_ABSENT_PROBE 注释),
            // 第二轮干净全 absent 且距首轮 ≥ 最小间隔才置位。
            let observed_any = variant_blob_present || shared_blob_present;
            let corroborated = if observed_any {
                UNIFIED_FIRST_ABSENT_PROBE
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(tag);
                true
            } else {
                let mut first = UNIFIED_FIRST_ABSENT_PROBE
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                match first.get(tag) {
                    Some(t) if t.elapsed() >= UNIFIED_CLEAR_LATCH_MIN_INTERVAL => {
                        first.remove(tag);
                        true
                    }
                    Some(_) => false,
                    None => {
                        first.insert(tag, Instant::now());
                        false
                    }
                }
            };
            if corroborated {
                UNIFIED_MIGRATION_CLEAR
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(tag);
            }
        } else {
            // 本轮不干净(源 unreadable / 删除失败):「连续两次」佐证链
            // 断裂,首轮时间戳作废。
            UNIFIED_FIRST_ABSENT_PROBE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(tag);
        }
        return Ok(());
    }

    // 本轮观察到真实旧内容:首轮全 absent 佐证作废(见
    // UNIFIED_FIRST_ABSENT_PROBE 注释)。
    UNIFIED_FIRST_ABSENT_PROBE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(tag);

    // 折叠:vault 现有值优先(entry().or_insert);read-back 校验折叠键
    // 全部在场(值不校验 —— or_insert 语义下他方同键新值合法胜出)。
    // folded 批次构建同样先到先得(2026-10-22 复审 I-1):迭代顺序
    // shared → variant → refresh,同键双源(shared 现行值 + variant 的
    // 2026-10-07 迁移残留旧副本)时 shared 优先,与 2026-10-21 前逐源
    // or_insert 进 vault 的语义一致。
    // 裸读路径(不经 load_vault_with,防迁移递归);vault 解析失败按空
    // map 继续 —— 折叠写同时是损坏自愈(内容反正已不可读,同 set 路径的
    // tolerate_corrupt 语义)。跨进程覆盖防御见 vault_rmw_verified_core。
    let mut folded: HashMap<String, String> = HashMap::new();
    for (k, v) in legacy_shared {
        // 2026-10-22 终审 M-1:经 vault_storage_key 映射 —— profile 键原样
        // (全局族,行为不变);游离的裸白名单键归 variant 域。裸键 verbatim
        // 写进 vault 会被 parse_vault 滤掉 = 静默丢失(构造上不可能,防御纵深)。
        folded
            .entry(vault_storage_key(region, staging, &k))
            .or_insert(v);
    }
    for (k, v) in legacy_variant {
        folded
            .entry(vault_storage_key(region, staging, &k))
            .or_insert(v);
    }
    if let Some(rt) = legacy_refresh {
        folded
            .entry(vault_storage_key(
                region,
                staging,
                LEGACY_AUTH_REFRESH_ACCOUNT,
            ))
            .or_insert(rt);
    }
    vault_rmw_verified_core_locked(
        tx,
        || read_vault_raw(be),
        |map| {
            for (k, v) in &folded {
                map.entry(k.clone()).or_insert_with(|| v.clone());
            }
        },
        |map| folded.keys().all(|k| map.contains_key(k)),
    )?;

    // 删除旧条目 —— 读/解析失败的源不删(其中的值没进 vault,删了就是
    // 永久丢失);删除失败记 delete_failed 并留 warn(2026-10-22 终审
    // Important 2a):净空标记以「纳入删除列表的旧条目全部删除成功」为
    // 前提,否则残留的 legacy 值会在用户删除该 key 后被下次迁移
    // or_insert 回 vault 复活(已删 secret 回魂 / 死 token 重放)。
    let mut delete_failed = false;
    let delete_legacy = |service: &str, account: &str, failed: &mut bool| {
        if let Err(e) = be.delete(service, account) {
            *failed = true;
            eprintln!("[vault] legacy delete {account} failed (retry next access): {e}");
        }
    };
    // blob 条目专用(2026-10-22 二审 Important 1 治本):删除失败时把本次
    // 已折叠的键从残留 blob 剥掉重写 —— 残留 blob 原样保留的话,用户之后
    // 删除某 key(vault 字段移除)时,下次 boot(净空标记未置位)迁移会把
    // 残留值 or_insert 回 vault,已删 secret 跨 boot 复活;剥空后无可复活
    // 内容,残留空条目由下次访问的 nothing_to_fold 分支兜底删除。剥字段
    // 重写也失败才维持原语义(记 delete_failed,不置净空标记,下次重试);
    // 剥成功同样记 delete_failed —— 残留条目(可能已空)还需下次访问删除。
    let delete_legacy_blob = |service: &str, folded: &[String], failed: &mut bool| {
        if let Err(e) = be.delete(service, SECRETS_BLOB_ACCOUNT) {
            eprintln!("[vault] legacy blob delete {service} failed, stripping folded keys: {e}");
            if let Err(e) = strip_folded_legacy_blob(be, service, folded) {
                eprintln!("[vault] legacy blob 剥离重写 {service} 失败(retry next access): {e}");
            }
            *failed = true;
        }
    };
    if !variant_blob_unreadable {
        delete_legacy_blob(variant, &variant_blob_folded, &mut delete_failed);
    }
    if !shared_blob_unreadable {
        delete_legacy_blob(shared, &shared_blob_folded, &mut delete_failed);
    }
    // refresh 读失败的源同理不删(值可能没进 vault)。
    if !refresh_unreadable {
        delete_legacy(variant, LEGACY_AUTH_REFRESH_ACCOUNT, &mut delete_failed);
    }
    // access_token 只删(2026-08-04 起无读点,永不进 vault);写成功后才删。
    delete_legacy(variant, LEGACY_AUTH_ACCESS_ACCOUNT, &mut delete_failed);
    // per-key 遗留:任一读 Err 时整组跳过(保守 —— 读失败的条目可能还存着
    // 没进 vault 的值;残留垃圾下次访问重试)。
    if !source_unreadable {
        for &key in ALLOWED_SECRET_KEYS.iter() {
            delete_legacy(variant, key, &mut delete_failed);
        }
    }
    if !source_unreadable && !delete_failed {
        UNIFIED_MIGRATION_CLEAR
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(tag);
    }
    Ok(())
}

/// vault 读(含迁移):`tolerate_corrupt` 只作用于 vault 自身解析失败 ——
/// get 路径传 false(报错而非静默当空,同 load_blob_shards 口径),RMW
/// 写路径传 true(显式写意图,旧内容反正已读不出)。keychain I/O 错误
/// 绝不容忍(防空 map 覆写丢 secret)。
/// **调用方必须已持有 `SECRET_BLOB_LOCK`**(经 `blob_lock()`)。
fn load_vault_with(
    be: &dyn SecretsBackend,
    region: Region,
    staging: bool,
    tolerate_corrupt: bool,
) -> Result<HashMap<String, String>, String> {
    let tx = VaultTransaction::begin(be)?;
    load_vault_locked(&tx, region, staging, tolerate_corrupt)
}

fn load_vault_locked(
    tx: &VaultTransaction<'_>,
    region: Region,
    staging: bool,
    tolerate_corrupt: bool,
) -> Result<HashMap<String, String>, String> {
    let be = tx.be;
    ensure_unified_migration_locked(tx, region, staging)?;
    match be.get(byok_keychain_service(), VAULT_ACCOUNT)? {
        None => Ok(HashMap::new()),
        Some(raw) => match parse_vault(&raw) {
            Ok(map) => Ok(map),
            Err(e) if tolerate_corrupt && e != VAULT_SCHEMA_UNSUPPORTED => {
                eprintln!("[vault] {e};按空 map 继续(显式写将覆盖不可读条目)");
                Ok(HashMap::new())
            }
            Err(e) => Err(e),
        },
    }
}

/// vault 写:空 map = 删条目(回「未配置」干净状态,同
/// `persist_blob_after_removal` 语义)。
/// **调用方必须已持有 `SECRET_BLOB_LOCK`**。
fn write_vault_with(be: &dyn SecretsBackend, map: &HashMap<String, String>) -> Result<(), String> {
    if map.is_empty() {
        be.delete(byok_keychain_service(), VAULT_ACCOUNT)
    } else {
        // 字符串元数据维持旧版 flat string-map 解析器兼容。
        let mut versioned = map.clone();
        versioned.insert(VAULT_SCHEMA_KEY.into(), VAULT_SCHEMA.into());
        be.set(
            byok_keychain_service(),
            VAULT_ACCOUNT,
            &serialize_blob(&versioned),
        )
    }
}

/// vault 裸读(不触发迁移 —— 迁移路径自用,防递归;RMW 重试循环也用
/// 它,避免每轮重跑迁移把待删残留 or_insert 回 vault)。解析失败按空
/// map 继续(损坏自愈,同 RMW 写路径 tolerate_corrupt 语义);keychain
/// I/O 错误上抛(防空 map 覆写丢 secret)。
/// **调用方必须已持有 `SECRET_BLOB_LOCK`**。
fn read_vault_raw(be: &dyn SecretsBackend) -> Result<HashMap<String, String>, String> {
    match be.get(byok_keychain_service(), VAULT_ACCOUNT)? {
        None => Ok(HashMap::new()),
        Some(raw) => match parse_vault(&raw) {
            Ok(map) => Ok(map),
            Err(e) if e == VAULT_SCHEMA_UNSUPPORTED => Err(e),
            Err(e) => {
                eprintln!("[vault] 解析失败,按空 map 继续(损坏自愈): {e}");
                Ok(HashMap::new())
            }
        },
    }
}

/// 乐观并发 RMW 的总尝试轮数(1 次首写 + 2 次重试,2026-10-22 master
/// 复审 B1「有界重试 2-3 次」)。
const VAULT_RMW_MAX_ATTEMPTS: usize = 3;

/// vault 乐观并发 read-modify-write(2026-10-22 master 复审 B1 治本)。
///
/// 背景:vault 是单 item 整 JSON 替换写,keyring 无 CAS;dev/prod(或
/// prod/intl)并跑时,一方 read→write 窗口内另一方的整 item 写会把它刚
/// 写入的内容整体覆盖 —— 写另一 variant 创建的 item 还可能触发 ACL
/// 弹窗,把窗口从毫秒拉长到分钟级。spec §4.4 此前「各写各的前缀字段,
/// 不相交不放大」的论证在整 item last-writer-wins 下不成立(写单元是
/// item 不是字段),本助手取代该论证:
///
/// 每轮**基于最新读**重放 `mutate` → 写 → read-back 校验 `verify`(本
/// 次意图已落盘:要写的键在且值一致 / 要删的键不在 / 折叠的键在)。双
/// 方都走本助手时互见收敛:A 的重试以 B 的最新写为底合并自己的键,B 的
/// read-back 同理。重试耗尽(对端持续高频写同 item,病态场景)返回
/// Err —— 调用方按 keychain 临时故障处理(下次访问重试),不静默丢写。
///
/// `read` 参数化:常规路径传「迁移一次后的裸读」,迁移折叠路径传裸读
/// (防递归)。**调用方必须已持有 `SECRET_BLOB_LOCK`**。
///
/// 历史旧writer的残留窗口(新版writer现由同一namespace文件锁串行):
/// ① read-back 只能捕捉落在「write 生效 → read-back」之间的对端写;落在
///    「read → write 生效」之间的对端写被本端整 item 写覆盖且**结构性不
///    可检出**(无 CAS 的固有盲区,此时双方都 verify 通过,对端的键静默
///    丢失 —— 「双方都走本助手即互见收敛」在该交错下不成立)。该盲区收
///    敛到微秒级的前提是**「始终允许」已授权**(本 PR 的设计前提:启动
///    至多 1 次授权,首个弹窗挂在 read 上、read 在弹窗后执行不产生陈旧
///    读);若用户对非创建方 variant 的写弹窗点「允许一次」,弹窗发生在
///    write 调用内部,把盲区拉长到分钟级 —— 彻底闭合需跨进程互斥
///    (gateway owner.json 先例),当前按已接受残留裁决。
/// ② 空 map 的删条目语义下,对端写落在「末轮读 → delete」之间会被一
///    并删除,同量级残留,接受。
/// ③ no-op 跳写(下方 M-1 分支)使 delete 类操作不再顺带自愈损坏的
///    vault(读成空 map → 意图已满足 → 坏 item 留原地,get 路径持续
///    Err 直到下一次 set 型写);低概率(需手工篡改),接受。
/// ④ no-op 分支的 verify 打的是内存快照而非新鲜 read-back —— 无写则
///    无弹窗拉伸,保鲜度窗口与 ① 同为微秒级,接受。
/// 持久inode只释放、不删除。新版writer按实际Keychain namespace共同串行。
fn acquire_vault_file_lock(
    root: &std::path::Path,
    identity: &str,
    timeout: std::time::Duration,
) -> Result<std::fs::File, String> {
    kaya_core::data_root::create_dir_all_0700(root)
        .map_err(|_| "keychain_vault_lock_unavailable")?;
    let name: String = identity.bytes().map(|b| format!("{b:02x}")).collect();
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts
        .open(root.join(format!("{name}.lock")))
        .map_err(|_| "keychain_vault_lock_unavailable")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|_| "keychain_vault_lock_unavailable")?;
    }
    let started = std::time::Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if started.elapsed() < timeout => {
                std::thread::sleep(std::time::Duration::from_millis(10))
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err("keychain_vault_lock_timeout".into())
            }
            Err(_) => return Err("keychain_vault_lock_unavailable".into()),
        }
    }
}

/// 同一namespace事务覆盖版本闸、迁移与全部旧源清理;只在包装入口取锁。
struct VaultTransaction<'a> {
    be: &'a dyn SecretsBackend,
    lock_root: Option<std::path::PathBuf>,
    _file: Option<std::fs::File>,
}

impl<'a> VaultTransaction<'a> {
    fn begin(be: &'a dyn SecretsBackend) -> Result<Self, String> {
        let lock_root = be.vault_lock_root()?;
        let file = lock_root
            .as_deref()
            .map(|root| {
                acquire_vault_file_lock(
                    root,
                    &vault_lock_identity(),
                    std::time::Duration::from_secs(2),
                )
            })
            .transpose()?;
        Ok(Self {
            be,
            lock_root,
            _file: file,
        })
    }
}

fn vault_lock_identity_for(profile: Option<&str>, staging: bool) -> String {
    format!(
        "{}:{VAULT_ACCOUNT}",
        dev_profile_service_for(byok_keychain_service(), profile, staging)
    )
}

fn vault_lock_identity() -> String {
    let current = dev_profile_namespace().read().unwrap();
    vault_lock_identity_for(current.profile.as_deref(), current.staging)
}

#[cfg(test)]
fn vault_rmw_verified_core(
    be: &dyn SecretsBackend,
    read: impl Fn() -> Result<HashMap<String, String>, String>,
    mutate: impl Fn(&mut HashMap<String, String>),
    verify: impl Fn(&HashMap<String, String>) -> bool,
) -> Result<(), String> {
    let tx = VaultTransaction::begin(be)?;
    vault_rmw_verified_core_locked(&tx, read, mutate, verify)
}

fn vault_rmw_verified_core_locked(
    tx: &VaultTransaction<'_>,
    read: impl Fn() -> Result<HashMap<String, String>, String>,
    mutate: impl Fn(&mut HashMap<String, String>),
    verify: impl Fn(&HashMap<String, String>) -> bool,
) -> Result<(), String> {
    let be = tx.be;
    let mut map = read()?;
    for attempt in 1..=VAULT_RMW_MAX_ATTEMPTS {
        let before = map.clone();
        mutate(&mut map);
        if map == before {
            // no-op = 意图在当前状态已满足(本模块全部调用方:mutate 幂等
            // 且 no-op ⟺ verify 成立)。跳过盲写(2026-10-22 复审 M-1)——
            // 无变化也整份写回的话,该写落进对端 read→write 窗口会覆盖对端
            // 新写,白耗对端的 read-back 重试预算(还白付一次 keychain 写
            // IPC)。verify 仍过一遍防未来调用方破坏等价(no-op 但意图未
            // 满足 = 调用方 bug,报错而非盲写)。
            if verify(&map) {
                return Ok(());
            }
            return Err("keychain vault: mutate 未改变内容但意图未满足(调用方 bug)".to_string());
        }
        {
            // 实际写入 vault 前后双递增版本与跨进程 credential.gate-epoch（零凭据计数文件）；
            // 仅在存在真实锁根时触发，避免纯内存 FakeSecretsBackend 单测串扰全局计数。
            if let Some(root) = tx.lock_root.as_deref() {
                with_credential_mutation(Some(root), || write_vault_with(be, &map))?;
            } else {
                write_vault_with(be, &map)?;
            }
        }
        map = read()?;
        if verify(&map) {
            return Ok(());
        }
        eprintln!("[vault] read-back 校验未过(第 {attempt} 轮,疑似跨进程并发写),基于最新读重试");
    }
    Err("keychain vault: 跨进程并发写冲突,read-back 校验重试耗尽".to_string())
}

/// 常规路径包装:迁移跑**一次**(不在重试循环里重跑 —— 迁移的
/// or_insert 会把删失败的 legacy 残留折回,与 delete 意图对打),随后
/// 各轮用裸读。
/// **调用方必须已持有 `SECRET_BLOB_LOCK`**。
fn vault_rmw_verified(
    be: &dyn SecretsBackend,
    region: Region,
    staging: bool,
    mutate: impl Fn(&mut HashMap<String, String>),
    verify: impl Fn(&HashMap<String, String>) -> bool,
) -> Result<(), String> {
    let tx = VaultTransaction::begin(be)?;
    vault_rmw_verified_locked(&tx, region, staging, mutate, verify)
}

fn vault_rmw_verified_locked(
    tx: &VaultTransaction<'_>,
    region: Region,
    staging: bool,
    mutate: impl Fn(&mut HashMap<String, String>),
    verify: impl Fn(&HashMap<String, String>) -> bool,
) -> Result<(), String> {
    ensure_unified_migration_locked(tx, region, staging)?;
    vault_rmw_verified_core_locked(tx, || read_vault_raw(tx.be), mutate, verify)
}

/// 解析 blob JSON;非白名单字段静默丢弃(防御:写入路径都过白名单,
/// 这里兜底手工塞进 Keychain 的杂字段/已退役 key)。
fn parse_blob(raw: &str) -> Result<HashMap<String, String>, String> {
    let map: HashMap<String, String> =
        serde_json::from_str(raw).map_err(|e| format!("keychain secrets blob 解析失败: {e}"))?;
    Ok(map
        .into_iter()
        .filter(|(k, _)| ALLOWED_SECRET_KEYS.contains(&k.as_str()) || is_llm_profile_key(k))
        .collect())
}

fn serialize_blob(map: &HashMap<String, String>) -> String {
    // HashMap<String, String> 的序列化不会失败;用 expect 而非静默兜底
    // —— 真失败时 panic 经 JoinError 上抛,比写个 "{}" 覆盖整份 blob 安全。
    serde_json::to_string(map).expect("HashMap<String, String> 序列化不可失败")
}

/// 2026-09-11(M2):Windows Credential Manager 的
/// `CRED_MAX_CREDENTIAL_BLOB_SIZE` = 2560 字节,keyring 对 password 按
/// UTF-16 长度(×2)校验 → 单条 password 实际上限约 1280 个 UTF-16 单元。
/// 合并 blob(4 个基础 secret + N 个 per-profile key)在 profile 一多时就
/// 会超限、写 keychain 报 `TooLong`,而 macOS Keychain 无此限制。修复:
/// 把整份 map 切成多个片,分别存 `secrets` / `secrets.1` / …。留安全
/// 余量取 1000 单元;小 map 只有 1 片 = 现有单条目行为(macOS 零回归)。
const SECRETS_SHARD_BUDGET_CHARS: usize = 1000;
/// 片上界(防御分区逻辑 bug 时在 keychain 上死循环)。远大于实际需要。
const MAX_SECRET_SHARDS: usize = 64;

fn shard_account(index: usize) -> String {
    if index == 0 {
        SECRETS_BLOB_ACCOUNT.to_string()
    } else {
        format!("{SECRETS_BLOB_ACCOUNT}.{index}")
    }
}

/// 本轮写使用的分片预算:Windows 用 1000(见常量注释);非 Windows 用
/// `usize::MAX` —— **只在 Windows 分片**,macOS/Linux 保持单条目 blob
/// (旧行为),零回归、也没有多分片的崩溃一致性成本。
fn shard_budget() -> usize {
    if cfg!(windows) {
        SECRETS_SHARD_BUDGET_CHARS
    } else {
        usize::MAX
    }
}

/// 把整份 map 按序列化长度切成 ≤ `budget` 的片。按键排序保证确定性
/// (便于测试)。单键自身超预算时单独成片(不比现状差)。纯函数,无 I/O。
fn partition_blob_shards(
    map: &HashMap<String, String>,
    budget: usize,
) -> Vec<HashMap<String, String>> {
    let mut keys: Vec<&String> = map.keys().collect();
    keys.sort();
    let mut shards: Vec<HashMap<String, String>> = Vec::new();
    let mut cur: HashMap<String, String> = HashMap::new();
    for k in keys {
        let mut trial = cur.clone();
        trial.insert(k.clone(), map[k].clone());
        // 用 UTF-16 单元数(keyring 在 Windows 上按 UTF-16 长度 ×2 校验
        // 2560 字节上限)。ASCII 秘密下与 chars 相同,但非 ASCII 时不会低
        // 估,保证「≤ budget 单元 → ≤ budget*2 字节」对任意内容成立。
        let len = serde_json::to_string(&trial)
            .map(|s| s.encode_utf16().count())
            .unwrap_or(usize::MAX);
        if len > budget && !cur.is_empty() {
            shards.push(std::mem::take(&mut cur));
        }
        cur.insert(k.clone(), map[k].clone());
    }
    if !cur.is_empty() || shards.is_empty() {
        shards.push(cur);
    }
    shards
}

/// 分片写:逐片 set;Windows 上再删除多余的历史尾片(片数变少时)。
/// 非 Windows 恒单分片,无尾片可清,跳过(不触碰多余 keychain 条目)。
fn write_blob_shards(service: &str, map: &HashMap<String, String>) -> Result<(), String> {
    let shards = partition_blob_shards(map, shard_budget());
    for (i, shard) in shards.iter().enumerate() {
        let account = shard_account(i);
        keychain_entry(service, &account)?
            .set_password(&serialize_blob(shard))
            .map_err(|e| format!("keychain set {account}: {e}"))?;
    }
    if cfg!(windows) {
        for i in shards.len()..MAX_SECRET_SHARDS {
            let account = shard_account(i);
            match keychain_entry(service, &account)?.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => {}
                Err(_) => break,
            }
        }
    }
    Ok(())
}

/// 分片读:`secrets` / `secrets.1` / … 直到 NoEntry,合并。
///
/// `tolerate_corrupt` 只作用于**解析**失败(与旧单条目实现同语义)。**绝不
/// 容忍 keychain I/O 错误** —— 一次 transient 读失败被当空 map 后,上游
/// set / delete 会以空 map 覆写 / 删除分片,把其余 secret 一起丢掉
/// (2026-09-11 review:旧实现只把 parse 错误交给 tolerate,keychain 错误
/// 一律上抛,分片重构最初把两者混为一谈)。
fn load_blob_shards(
    service: &str,
    tolerate_corrupt: bool,
) -> Result<HashMap<String, String>, String> {
    let mut map = HashMap::new();
    // 非 Windows 恒单分片 —— 只读 shard 0,不多打一次 keychain(macOS
    // Keychain 每次访问都可能有 ACL 成本,保持与旧实现同为 1 次读)。
    let count = if cfg!(windows) { MAX_SECRET_SHARDS } else { 1 };
    for i in 0..count {
        let account = shard_account(i);
        match keychain_entry(service, &account)?.get_password() {
            Ok(raw) => match parse_blob(&raw) {
                Ok(m) => {
                    for (k, v) in m {
                        map.insert(k, v);
                    }
                }
                Err(e) if tolerate_corrupt && e != VAULT_SCHEMA_UNSUPPORTED => {
                    eprintln!("[secrets] {e};按空 map 继续(显式写将覆盖不可读条目)");
                }
                Err(e) => return Err(e),
            },
            Err(keyring::Error::NoEntry) => break,
            Err(e) => return Err(format!("keychain get {account}: {e}")),
        }
    }
    Ok(map)
}

/// 删除所有分片(最后一条 secret 被删时回到「未配置」干净状态)。
fn delete_all_blob_shards(service: &str) -> Result<(), String> {
    let count = if cfg!(windows) { MAX_SECRET_SHARDS } else { 1 };
    for i in 0..count {
        let account = shard_account(i);
        match keychain_entry(service, &account)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => {}
            Err(e) => return Err(format!("keychain delete {account}: {e}")),
        }
    }
    Ok(())
}

/// 读合并条目,并把 2026-08-25 前的旧 per-key 条目一次性迁入:blob
/// 缺失的 key 命中旧条目时先写回 blob 再删旧条目;blob 已有权威值的
/// key 直接幂等删旧条目(不写 blob)—— 任何一步失败都不丢 secret;
/// 旧条目删除失败仅遗留垃圾,下次访问重试。旧条目读被拒/锁定同样
/// 不阻断(跳过该 key)。
///
/// 迁移写(blob set)失败**不返回 Err**:legacy 值已成功读进 map,
/// 数据原样未动,照常返回 map、下次访问自然重试迁移 —— 否则 get 从
/// 纯读变成「读+写」会引入新失败模式(可读的 secret 因迁移写失败
/// 被报成读取失败,挡住 boot 回填与 channel_start,review R1 I1)。
///
/// tolerate_corrupt:set/delete 传 true(blob 不可解析时按空 map 继续
/// —— 显式写意图,旧内容反正已读不出);get 传 false,报错而非静默
/// 返回 None(否则表现为「key 丢了」且无任何提示)。
fn load_blob_migrating(
    service: &str,
    tolerate_corrupt: bool,
) -> Result<HashMap<String, String>, String> {
    let mut map = load_blob_shards(service, tolerate_corrupt)?;
    let mut migrated: Vec<keyring::Entry> = Vec::new();
    for &key in ALLOWED_SECRET_KEYS.iter() {
        let legacy = keychain_entry(service, key)?;
        if map.contains_key(key) {
            // blob 已有权威值:旧 per-key 条目只是垃圾(blob 写成功但
            // 上次删旧条目失败的路径),幂等清理,失败无害。
            let _ = legacy.delete_credential();
            continue;
        }
        match legacy.get_password() {
            Ok(v) => {
                map.insert(key.to_string(), v);
                migrated.push(legacy);
            }
            Err(keyring::Error::NoEntry) => {}
            Err(e) => eprintln!("[secrets] legacy keychain read {key} skipped: {e}"),
        }
    }
    if !migrated.is_empty() {
        if let Err(e) = write_blob_shards(service, &map) {
            // 见函数头注释:写失败不丢已读到的值,下次访问重试迁移。
            eprintln!(
                "[secrets] migrate write {SECRETS_BLOB_ACCOUNT} failed (retry next access): {e}"
            );
            return Ok(map);
        }
        for legacy in migrated {
            if let Err(e) = legacy.delete_credential() {
                eprintln!("[secrets] legacy keychain delete failed: {e}");
            }
        }
    }
    Ok(map)
}

/// 读 blob:variant 命名空间走 `load_blob_migrating`(顺带做 2026-08-25 前
/// 的 legacy per-key 迁移);共享 BYOK 命名空间(`com.kaya.byok`)是本版新增,
/// 历史上没有任何 legacy per-key 条目,直接 `load_blob_shards` —— 省掉每次
/// profile key 访问对 6 个恒 NoEntry 账户的探测(macOS Keychain 每次访问
/// 都有 ACL 成本;2026-10-07 发版 review M6)。
fn load_blob_for_service(
    service: &str,
    tolerate_corrupt: bool,
) -> Result<HashMap<String, String>, String> {
    if service == byok_keychain_service() {
        load_blob_shards(service, tolerate_corrupt)
    } else {
        load_blob_migrating(service, tolerate_corrupt)
    }
}

/// 从 blob 删掉一个 key 后的落盘:map 空了删全部 shard(回「未配置」
/// 干净状态),否则重写。delete 命令与 profile key 的迁移/旧位清理共用。
fn persist_blob_after_removal(
    service: &str,
    map: &HashMap<String, String>,
    key: &str,
) -> Result<(), String> {
    if map.is_empty() {
        // 最后一条 secret 删掉后所有分片移除。
        delete_all_blob_shards(service)
    } else {
        write_blob_shards(service, map).map_err(|e| format!("keychain set (delete {key}): {e}"))
    }
}

/// 单个命名空间内的完整删除(原 secret_delete_sync 主体,2026-10-07 抽出):
/// blob 移除 + 旧 per-key 条目幂等清理(2026-08-25 前布局,NoEntry 不算
/// 失败,同 clear_tokens 语义)+ 空 blob 清 shard。
/// **调用方必须已持有 `SECRET_BLOB_LOCK`**。
fn delete_key_in_namespace(service: &str, key: &str) -> Result<(), String> {
    let mut map = load_blob_for_service(service, true)?;
    map.remove(key);
    if let Ok(legacy) = keychain_entry(service, key) {
        let _ = legacy.delete_credential();
    }
    persist_blob_after_removal(service, &map, key)
}

/// pub(crate):IM channel(Task 7)的 channel_start 复用本函数读渠道
/// 凭据 —— 非 profile key 与前端 secret_get 命令同一 service namespace
/// (region/staging 对齐),dev/prod/intl 隔离行为一致;per-entry BYOK key
/// 走共享命名空间 + 惰性迁移(见文件头注释)。可见性仅放宽到 crate 内。
///
/// 2026-10-21 统一条目:锁与布局判定上移到这里(包装层),存储读写按
/// `BlobLayout` 分流 —— Unified(macOS)走 vault,Legacy(Windows)逐字
/// 保留 2026-10-21 前行为。
pub(crate) fn secret_get_sync(
    region: Region,
    staging: bool,
    key: &str,
) -> Result<Option<String>, String> {
    let _g = blob_lock();
    secret_get_with(
        crate::isolated_test::active_secrets_backend(),
        blob_layout(),
        region,
        staging,
        key,
    )
}

/// get 的布局分流实现。
/// ⚠️ backend 注入只覆盖 Unified 分支:Legacy 分支逐字保留 2026-10-21 前
/// 实现,直通 keychain_entry 系函数(profile_key_get_sync /
/// load_blob_migrating),不经 `be` —— fake 无法覆盖该分支,Legacy 行为
/// 由 Windows CI / 真机保障(2026-10-22 终审 Minor 3,修正此前「Legacy
/// 可注入覆盖」的 overclaim)。
/// **调用方必须已持有 `SECRET_BLOB_LOCK`**(经 `blob_lock()`)。
fn secret_get_with(
    be: &dyn SecretsBackend,
    layout: BlobLayout,
    region: Region,
    staging: bool,
    key: &str,
) -> Result<Option<String>, String> {
    if key.starts_with(ENDPOINT_BINDING_KEY_PREFIX) {
        return Err(ENDPOINT_BINDING_RESERVED_ERR.into());
    }
    if layout == BlobLayout::Unified {
        if key == PROXY_PASSWORD_KEY {
            return proxy_password_get_unified(be, region, staging);
        }
        let map = load_vault_with(be, region, staging, false)?;
        // 不存在 = 未配置过(或已清空),不是错误 —— 前端按 None 处理。
        return Ok(map.get(&vault_storage_key(region, staging, key)).cloned());
    }
    if key == PROXY_PASSWORD_KEY {
        return proxy_password_get_legacy();
    }
    if is_shared_secret_key(key) {
        return profile_key_get_sync(region, staging, key);
    }
    let map = load_blob_migrating(keychain_service(region, staging), false)?;
    Ok(map.get(key).cloned())
}

/// proxy password 的 Unified 读路径:共享裸键优先;旧版(c4a4de71)按保存时
/// variant 写入的 `authv:<tag>:proxy_password` 逐 variant 回退,命中即写共享
/// 并清全部旧副本 —— 同一次保存后从任意 region/staging 启动都必须读到。
/// 迁移写失败不丢已读到的值(返回旧值,下次访问重试)。
/// **调用方必须已持有 `SECRET_BLOB_LOCK`**。
fn proxy_password_get_unified(
    be: &dyn SecretsBackend,
    region: Region,
    staging: bool,
) -> Result<Option<String>, String> {
    let tx = VaultTransaction::begin(be)?;
    let map = load_vault_locked(&tx, region, staging, false)?;
    if let Some(shared) = map.get(PROXY_PASSWORD_KEY) {
        return Ok(Some(shared.clone()));
    }
    let Some(old_key) = VARIANT_TAGS
        .iter()
        .map(|tag| proxy_variant_vault_key(tag))
        .find(|key| map.contains_key(key))
    else {
        return Ok(None);
    };
    let value = map[&old_key].clone();
    // 迁移写必须走乐观 RMW:整份盲写会覆盖其它进程(dev/prod)在这期间
    // 写入的 auth / search / BYOK secret。mutate 基于每轮最新读,并保留
    // 并发写入的共享值(不拿旧副本覆盖它)。
    let resolved: Mutex<Option<String>> = Mutex::new(None);
    let migration = vault_rmw_verified_core_locked(
        &tx,
        || read_vault_raw(be),
        |map| {
            let value = map
                .get(PROXY_PASSWORD_KEY)
                .cloned()
                .or_else(|| map.get(&old_key).cloned());
            if let Some(value) = value {
                *resolved.lock().unwrap_or_else(|e| e.into_inner()) = Some(value.clone());
                map.insert(PROXY_PASSWORD_KEY.to_string(), value);
            }
            remove_proxy_variant_vault_copies(map);
        },
        |map| match resolved.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            Some(value) => {
                map.get(PROXY_PASSWORD_KEY) == Some(value) && has_no_proxy_variant_vault_copies(map)
            }
            // 旧副本已被并发删除:意图退化为「不复活」。
            None => !map.contains_key(PROXY_PASSWORD_KEY) && has_no_proxy_variant_vault_copies(map),
        },
    );
    if let Err(e) = migration {
        eprintln!("[vault] proxy password 迁移写入失败(下次访问重试): {e}");
    }
    Ok(resolved
        .into_inner()
        .unwrap_or_else(|e| e.into_inner())
        .or(Some(value)))
}

/// proxy password 的 Legacy(Windows)读路径:共享 blob 优先;旧 variant blob
/// 逐 namespace 回退,命中即写共享并删旧位。与 Unified 路径等价,失败语义
/// 同 [`profile_key_get_sync`]。
/// **调用方必须已持有 `SECRET_BLOB_LOCK`**。
fn proxy_password_get_legacy() -> Result<Option<String>, String> {
    let shared = byok_keychain_service();
    let shared_map = load_blob_for_service(shared, false)?;
    if let Some(value) = shared_map.get(PROXY_PASSWORD_KEY) {
        return Ok(Some(value.clone()));
    }
    for service in all_variant_services() {
        let mut variant_map = load_blob_migrating(service, false)?;
        let Some(value) = variant_map.get(PROXY_PASSWORD_KEY).cloned() else {
            continue;
        };
        let mut map = shared_map.clone();
        map.insert(PROXY_PASSWORD_KEY.to_string(), value.clone());
        match write_blob_shards(shared, &map) {
            Ok(()) => {
                variant_map.remove(PROXY_PASSWORD_KEY);
                if let Err(e) =
                    persist_blob_after_removal(service, &variant_map, PROXY_PASSWORD_KEY)
                {
                    eprintln!(
                        "[secrets] variant copy of {PROXY_PASSWORD_KEY} delete after migration failed (stale garbage only): {e}"
                    );
                }
            }
            Err(e) => eprintln!(
                "[secrets] proxy password migration to shared namespace failed (retry next access): {e}"
            ),
        }
        return Ok(Some(value));
    }
    Ok(None)
}

/// per-entry BYOK key 的读路径(2026-10-07):共享命名空间优先;未命中
/// 回退 variant 命名空间(本版之前的存放处),命中即**惰性迁移** —— 写
/// 共享 blob,成功后从 variant blob 删除。迁移语义照 load_blob_migrating:
/// 任何一步失败都不丢 secret;迁移写失败**不返回 Err**(值已读到,照常
/// 返回,下次访问重试);删 variant 旧位失败仅留垃圾(共享侧已是权威)。
/// 调用方已持有 `SECRET_BLOB_LOCK`,两个命名空间的 read-modify-write 都在
/// 同一把锁内完成,不嵌套取锁。
fn profile_key_get_sync(
    region: Region,
    staging: bool,
    key: &str,
) -> Result<Option<String>, String> {
    let shared = byok_keychain_service();
    let shared_map = load_blob_for_service(shared, false)?;
    let shared_hit = shared_map.get(key).cloned();
    // 共享命中即返回,不读 variant(少一次 keychain 访问/ACL 弹窗)。
    let mut variant_map = if shared_hit.is_none() {
        load_blob_migrating(keychain_service(region, staging), false)?
    } else {
        HashMap::new()
    };
    let (value, migrate) = profile_read_decision(shared_hit, variant_map.get(key).cloned());
    if migrate {
        let v = value.clone().expect("migrate 蕴含 variant 命中");
        let mut map = shared_map;
        map.insert(key.to_string(), v);
        match write_blob_shards(shared, &map) {
            Ok(()) => {
                variant_map.remove(key);
                if let Err(e) = persist_blob_after_removal(
                    keychain_service(region, staging),
                    &variant_map,
                    key,
                ) {
                    eprintln!("[secrets] variant copy of {key} delete after migration failed (stale garbage only): {e}");
                }
            }
            Err(e) => eprintln!(
                "[secrets] BYOK key {key} migration to shared namespace failed (retry next access): {e}"
            ),
        }
    }
    Ok(value)
}

/// pub(crate):飞书扫码即连(Task 11)的 provision 成功路径复用本函数把
/// App Secret 写入 keychain —— 非 profile key 与前端 secret_set 命令同一
/// service namespace(region/staging 对齐);per-entry BYOK key 写共享命名
/// 空间。secret 绝不经命令返回值/日志外泄。
///
/// 2026-10-21 统一条目:锁与布局判定上移到这里(包装层),存储读写按
/// `BlobLayout` 分流 —— Unified(macOS)走 vault,Legacy(Windows)逐字
/// 保留 2026-10-21 前行为。
/// Keychain secret 变更版本号：每次凭据写/删前后单调递增，
/// 供远程 BYOK 缓存命中复核与首次 HTTP 请求前版本票据校验使用（#12 / #11）。
static SECRET_CREDENTIAL_VERSION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

pub(crate) fn secret_credential_version() -> u64 {
    SECRET_CREDENTIAL_VERSION.load(Ordering::SeqCst)
}

/// 仅测试：按规范化 `vault_locks_dir` 递增该目录的进程内凭据原子计数，
/// 绝不触碰全局 `SECRET_CREDENTIAL_VERSION` 或其他并行测试临时目录的票据。
#[cfg(test)]
pub(crate) fn bump_credential_dir_version_for_test(vault_locks_dir: &std::path::Path) {
    bump_credential_dir_counter(vault_locks_dir);
}

/// 仅测试：同时递增 `SECRET_CREDENTIAL_VERSION` 与指定 `vault_locks_dir` 目录计数，
/// 供持有 `HOME_LOCK` 且同时核验全局版本与目录票据的远端缓存测试使用；
/// 不再通过进程全局测试计数串扰其他独立 tempdir 的 `capture_credential_version_ticket_at`。
#[cfg(test)]
pub(crate) fn bump_credential_version_at_for_test(vault_locks_dir: &std::path::Path) {
    SECRET_CREDENTIAL_VERSION.fetch_add(1, Ordering::SeqCst);
    bump_credential_dir_counter(vault_locks_dir);
}

/// 按规范化 `vault_locks_dir` 弱缓存进程内凭据原子版本：
/// 存活票据持有强引用，同目录写入即时可见，不同 HOME/测试临时目录完全隔离。
fn credential_dir_versions() -> &'static parking_lot::Mutex<
    HashMap<std::path::PathBuf, std::sync::Weak<std::sync::atomic::AtomicU64>>,
> {
    static VERSIONS: OnceLock<
        parking_lot::Mutex<
            HashMap<std::path::PathBuf, std::sync::Weak<std::sync::atomic::AtomicU64>>,
        >,
    > = OnceLock::new();
    VERSIONS.get_or_init(Default::default)
}

fn get_or_create_credential_dir_counter(
    canonical_dir: &std::path::Path,
) -> Arc<std::sync::atomic::AtomicU64> {
    let mut map = credential_dir_versions().lock();
    map.retain(|_, weak| weak.strong_count() > 0);
    if let Some(existing) = map.get(canonical_dir).and_then(std::sync::Weak::upgrade) {
        return existing;
    }
    let counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
    map.insert(canonical_dir.to_path_buf(), Arc::downgrade(&counter));
    counter
}

fn bump_credential_dir_counter(vault_locks_dir: &std::path::Path) {
    let Ok(canonical_dir) = vault_locks_dir.canonicalize() else {
        return;
    };
    let counter = {
        let mut map = credential_dir_versions().lock();
        map.retain(|_, weak| weak.strong_count() > 0);
        map.get(&canonical_dir).and_then(std::sync::Weak::upgrade)
    };
    if let Some(counter) = counter {
        counter.fetch_add(1, Ordering::SeqCst);
    }
}

/// 当前生效 `HOME` 对应的 `~/.kaya/vault-locks` 目录（动态按环境变量解析，不跨 HOME 缓存单路径）。
fn current_vault_locks_dir() -> Option<std::path::PathBuf> {
    kaya_core::data_root::kaya_root().map(|p| p.join("vault-locks"))
}

fn credential_epoch_source_and_handle(
    vault_locks_dir: &std::path::Path,
) -> Result<
    (
        Arc<parking_lot::RwLock<()>>,
        Arc<kaya_core::coordination::work_store::gate_epoch::GateEpoch>,
    ),
    String,
> {
    kaya_core::data_root::create_dir_all_0700(vault_locks_dir)
        .map_err(|_| "credential_epoch_unavailable".to_owned())?;
    let canonical_dir = vault_locks_dir
        .canonicalize()
        .map_err(|_| "credential_epoch_unavailable".to_owned())?;
    let control_path = canonical_dir.join("credential");

    type SourceLock = parking_lot::RwLock<()>;
    static SOURCES: OnceLock<
        parking_lot::Mutex<HashMap<std::path::PathBuf, std::sync::Weak<SourceLock>>>,
    > = OnceLock::new();
    let source = {
        let mut sources = SOURCES.get_or_init(Default::default).lock();
        sources.retain(|_, s| s.strong_count() > 0);
        if let Some(existing) = sources
            .get(&control_path)
            .and_then(std::sync::Weak::upgrade)
        {
            existing
        } else {
            let created = Arc::new(SourceLock::new(()));
            sources.insert(control_path.clone(), Arc::downgrade(&created));
            created
        }
    };
    let epoch = open_or_reuse_credential_gate_epoch(&control_path)?;
    Ok((source, epoch))
}

/// 在 `vault_locks_dir` 下为 `credential.gate-epoch` 执行受同路径独占写锁保护的短临界区。
/// `GateEpoch::for_control_path` 会自动给 `credential` 追加 `.gate-epoch` 后缀，
/// 最终落盘为 `<vault_locks_dir>/credential.gate-epoch`（64B 无敏感信息的单调计数文件）。
fn with_credential_epoch_control<T>(
    vault_locks_dir: &std::path::Path,
    f: impl FnOnce(
        &Arc<kaya_core::coordination::work_store::gate_epoch::GateEpoch>,
        &kaya_core::coordination::work_store::gate_epoch::GateEpochControlLock<'_>,
    ) -> Result<T, String>,
) -> Result<T, String> {
    let (source, epoch) = credential_epoch_source_and_handle(vault_locks_dir)?;
    let _source = source
        .try_write_for(std::time::Duration::from_secs(2))
        .ok_or_else(|| "credential_epoch_unavailable".to_owned())?;
    let control = epoch
        .lock_control()
        .map_err(|_| "credential_epoch_unavailable".to_owned())?;
    f(&epoch, &control)
}

/// 只读凭据票据捕获路径使用的共享控制锁：与并发读端共享，与写端变更互斥。
fn with_credential_epoch_read<T>(
    vault_locks_dir: &std::path::Path,
    f: impl FnOnce(
        &Arc<kaya_core::coordination::work_store::gate_epoch::GateEpoch>,
        &kaya_core::coordination::work_store::gate_epoch::GateEpochSharedLock<'_>,
    ) -> Result<T, String>,
) -> Result<T, String> {
    let (source, epoch) = credential_epoch_source_and_handle(vault_locks_dir)?;
    let _source = source
        .try_read_for(std::time::Duration::from_secs(2))
        .ok_or_else(|| "credential_epoch_unavailable".to_owned())?;
    let control = epoch
        .lock_control_shared()
        .map_err(|_| "credential_epoch_unavailable".to_owned())?;
    f(&epoch, &control)
}

/// 按规范化 `control_path` 弱缓存已打开的 `GateEpoch`：
/// - 只要进程内仍有存活票据，写侧 bump 即可零打开开销原子递增；
/// - 全部票据 drop 后自动释放文件句柄，不阻断测试 tempdir 清理，也绝不跨 HOME 复用。
fn credential_epoch_cache() -> &'static parking_lot::Mutex<
    HashMap<
        std::path::PathBuf,
        std::sync::Weak<kaya_core::coordination::work_store::gate_epoch::GateEpoch>,
    >,
> {
    static CACHE: OnceLock<
        parking_lot::Mutex<
            HashMap<
                std::path::PathBuf,
                std::sync::Weak<kaya_core::coordination::work_store::gate_epoch::GateEpoch>,
            >,
        >,
    > = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn open_or_reuse_credential_gate_epoch(
    canonical_control_path: &std::path::Path,
) -> Result<Arc<kaya_core::coordination::work_store::gate_epoch::GateEpoch>, String> {
    {
        let mut cache = credential_epoch_cache().lock();
        cache.retain(|_, weak| weak.strong_count() > 0);
        if let Some(existing) = cache
            .get(canonical_control_path)
            .and_then(std::sync::Weak::upgrade)
        {
            return Ok(existing);
        }
    }
    let epoch = kaya_core::coordination::work_store::gate_epoch::GateEpoch::for_control_path(
        canonical_control_path,
    )
    .map_err(|_| "credential_epoch_unavailable".to_owned())?;
    let mut cache = credential_epoch_cache().lock();
    cache.retain(|_, weak| weak.strong_count() > 0);
    if let Some(existing) = cache
        .get(canonical_control_path)
        .and_then(std::sync::Weak::upgrade)
    {
        return Ok(existing);
    }
    cache.insert(canonical_control_path.to_path_buf(), Arc::downgrade(&epoch));
    Ok(epoch)
}

/// 跨进程凭据版本票据：同时绑定进程内凭据版本（默认路径绑定全局
/// `SECRET_CREDENTIAL_VERSION` + 目录级计数；显式目录路径绑定目录级计数）与
/// `~/.kaya/vault-locks/credential.gate-epoch` 跨进程原子代际。
///
/// 捕获失败（目录不可用 / 控制文件损坏 / 捕获期间并发变更）一律 fail-closed，`is_current()` 返回 false。
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub(crate) struct CredentialVersionTicket {
    global_version: Option<u64>,
    dir_counter: Option<Arc<std::sync::atomic::AtomicU64>>,
    dir_version: u64,
    gate_ticket: Option<kaya_core::coordination::work_store::gate_epoch::GateEpochTicket>,
}

impl CredentialVersionTicket {
    fn invalid() -> Self {
        Self {
            global_version: None,
            dir_counter: None,
            dir_version: 0,
            gate_ticket: None,
        }
    }

    /// 零 I/O 原子校验：检查进程内版本号与跨进程 `GateEpoch` 均未变化。
    #[allow(dead_code)]
    pub(crate) fn is_current(&self) -> bool {
        if let Some(expected_global) = self.global_version {
            if secret_credential_version() != expected_global {
                return false;
            }
        }
        let Some(counter) = &self.dir_counter else {
            return false;
        };
        if counter.load(Ordering::SeqCst) != self.dir_version {
            return false;
        }
        self.gate_ticket.as_ref().is_some_and(
            kaya_core::coordination::work_store::gate_epoch::GateEpochTicket::is_current,
        )
    }

    pub(crate) fn try_with_current<T>(&self, step: impl FnOnce() -> T) -> Option<T> {
        self.gate_ticket
            .as_ref()?
            .try_with_current(|| self.is_current().then(step))
            .flatten()
    }

    #[cfg(test)]
    fn in_process_version_unchanged(&self) -> bool {
        self.dir_counter
            .as_ref()
            .is_some_and(|c| c.load(Ordering::SeqCst) == self.dir_version)
    }
}

fn capture_credential_version_ticket_inner(
    vault_locks_dir: &std::path::Path,
    bind_global_version: bool,
) -> CredentialVersionTicket {
    let global_version = bind_global_version.then(secret_credential_version);
    let captured = with_credential_epoch_read(vault_locks_dir, |epoch, control| {
        let canonical_dir = vault_locks_dir
            .canonicalize()
            .map_err(|_| "credential_epoch_unavailable".to_owned())?;
        let dir_counter = get_or_create_credential_dir_counter(&canonical_dir);
        let dir_version = dir_counter.load(Ordering::SeqCst);
        let gate_ticket = epoch
            .ticket_shared(control)
            .map_err(|_| "credential_epoch_unavailable".to_owned())?;
        Ok((dir_counter, dir_version, gate_ticket))
    });
    match captured {
        Ok((dir_counter, dir_version, gate_ticket))
            if dir_counter.load(Ordering::SeqCst) == dir_version
                && global_version.is_none_or(|v| secret_credential_version() == v) =>
        {
            CredentialVersionTicket {
                global_version,
                dir_counter: Some(dir_counter),
                dir_version,
                gate_ticket: Some(gate_ticket),
            }
        }
        _ => CredentialVersionTicket::invalid(),
    }
}

/// 在指定 `vault-locks` 目录上捕获跨进程凭据版本票据（与其它测试临时目录的进程内写入隔离）。
#[allow(dead_code)]
pub(crate) fn capture_credential_version_ticket_at(
    vault_locks_dir: &std::path::Path,
) -> CredentialVersionTicket {
    capture_credential_version_ticket_inner(vault_locks_dir, false)
}

/// 在当前 `HOME` 对应的 `~/.kaya/vault-locks` 上捕获跨进程凭据版本票据。
#[allow(dead_code)]
pub(crate) fn capture_credential_version_ticket() -> CredentialVersionTicket {
    match current_vault_locks_dir() {
        Some(dir) => capture_credential_version_ticket_inner(&dir, true),
        None => CredentialVersionTicket::invalid(),
    }
}

/// 仅测试：通过独立 `GateEpoch` 句柄模拟跨进程凭据变更，不触碰进程内 `SECRET_CREDENTIAL_VERSION`。
#[cfg(test)]
pub(crate) fn bump_credential_gate_epoch_cross_process_at_for_test(
    vault_locks_dir: &std::path::Path,
) -> Result<(), String> {
    kaya_core::data_root::create_dir_all_0700(vault_locks_dir)
        .map_err(|_| "credential_epoch_unavailable".to_owned())?;
    let control_path = vault_locks_dir
        .canonicalize()
        .map_err(|_| "credential_epoch_unavailable".to_owned())?
        .join("credential");
    let epoch =
        kaya_core::coordination::work_store::gate_epoch::GateEpoch::for_control_path(&control_path)
            .map_err(|_| "credential_epoch_unavailable".to_owned())?;
    let _control = epoch
        .lock_control()
        .map_err(|_| "credential_epoch_unavailable".to_owned())?;
    epoch.bump();
    Ok(())
}

/// 仅测试：在当前 `HOME` 对应的 `vault-locks` 目录下模拟跨进程凭据代际递增。
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn bump_credential_gate_epoch_cross_process_for_test() -> Result<(), String> {
    let dir = current_vault_locks_dir().ok_or_else(|| "credential_epoch_unavailable".to_owned())?;
    bump_credential_gate_epoch_cross_process_at_for_test(&dir)
}

/// 在真实写端复用凭据控制锁。统一 vault 只在最内层实际写入时取锁，
/// 旧布局则保护整次写入，避免嵌套 vault / blob 锁形成反向依赖。
fn with_credential_mutation<T>(
    vault_locks_dir: Option<&std::path::Path>,
    mutate: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    use kaya_core::coordination::work_store::gate_epoch::GateEpoch;
    struct Finish<'a>(Option<(&'a std::path::Path, &'a GateEpoch)>);
    impl Finish<'_> {
        fn bump(&self) {
            SECRET_CREDENTIAL_VERSION.fetch_add(1, Ordering::SeqCst);
            if let Some((dir, epoch)) = self.0 {
                bump_credential_dir_counter(dir);
                epoch.bump();
            }
        }
    }
    impl Drop for Finish<'_> {
        fn drop(&mut self) {
            self.bump();
        }
    }
    if let Some(dir) = vault_locks_dir {
        with_credential_epoch_control(dir, |epoch, _| {
            let finish = Finish(Some((dir, epoch)));
            finish.bump();
            mutate()
        })
    } else {
        let finish = Finish(None);
        finish.bump();
        mutate()
    }
}

fn legacy_credential_epoch_dir(layout: BlobLayout) -> Option<std::path::PathBuf> {
    (layout == BlobLayout::Legacy)
        .then(current_vault_locks_dir)
        .flatten()
}

pub(crate) struct ProviderVaultCredential {
    pub(crate) key: Option<String>,
    pub(crate) binding: Option<String>,
    pub(crate) backfill_done: bool,
}

/// Apple Silicon 上一个供应商的密钥和端点绑定共用同一次 vault 事务。
/// 升级前仅有密钥的旧记录仍可读取，并会在启动或列表读取时一次性回填绑定并封存完成水位；
/// 水位封存后未绑定密钥及已绑定但与磁盘端点不匹配的记录均拒绝出站。通用 IPC 不接受带冒号的键，
/// 内部 `secret_*_sync` 亦拒收 `llm_api_key_:*`，通用 `secret_set` / `secret_delete` 拒收 `llm_api_key_p_*`。
pub struct ProviderVault<'a> {
    pub(crate) be: &'a dyn SecretsBackend,
    pub(crate) region: Region,
    pub(crate) staging: bool,
}

impl ProviderVault<'_> {
    fn names(id: &str) -> Result<[String; 2], String> {
        if !crate::model_library::is_valid_provider_id(id) {
            return Err("model_provider_configuration_changed".into());
        }
        Ok([
            crate::model_library::api_key_name(id),
            format!("{ENDPOINT_BINDING_ENTRY_PREFIX}{id}"),
        ])
    }

    pub(crate) fn is_backfill_done(&self) -> Result<bool, String> {
        let _guard = blob_lock();
        let map = load_vault_with(self.be, self.region, self.staging, false)?;
        Ok(map
            .get(ENDPOINT_BINDING_BACKFILL_WATERMARK_KEY)
            .map(String::as_str)
            == Some(ENDPOINT_BINDING_BACKFILL_WATERMARK_VALUE))
    }

    pub(crate) fn read_state(&self, id: &str) -> Result<ProviderVaultCredential, String> {
        let names = Self::names(id)?;
        let _guard = blob_lock();
        let mut map = load_vault_with(self.be, self.region, self.staging, false)?;
        let backfill_done = map
            .get(ENDPOINT_BINDING_BACKFILL_WATERMARK_KEY)
            .map(String::as_str)
            == Some(ENDPOINT_BINDING_BACKFILL_WATERMARK_VALUE);
        let [key, binding] = names.map(|name| map.remove(&name));
        Ok(ProviderVaultCredential {
            key,
            binding,
            backfill_done,
        })
    }

    #[cfg(test)]
    pub(crate) fn read(&self, id: &str) -> Result<[Option<String>; 2], String> {
        let state = self.read_state(id)?;
        Ok([state.key, state.binding])
    }

    /// 为缺少 `endpoint_v1` 绑定的存量供应商密钥一次性补齐绑定并封存迁移水位。
    /// 水位已封存或没有任何 per-profile BYOK 密钥（`llm_api_key_p_*` / `llm_api_key_m_*`）
    /// 时零写入直接返回 `Ok(0)`；已存在绑定时绝不覆盖。
    pub(crate) fn backfill_missing_bindings<F>(
        &self,
        provider_ids: &[String],
        mut compute_binding: F,
    ) -> Result<usize, String>
    where
        F: FnMut(&str, &str) -> Result<String, String>,
    {
        let _guard = blob_lock();
        let current = load_vault_with(self.be, self.region, self.staging, false)?;
        if current
            .get(ENDPOINT_BINDING_BACKFILL_WATERMARK_KEY)
            .map(String::as_str)
            == Some(ENDPOINT_BINDING_BACKFILL_WATERMARK_VALUE)
        {
            return Ok(0);
        }
        if !current.keys().any(|key| is_llm_profile_key(key)) {
            return Ok(0);
        }
        let mut seen = std::collections::HashSet::new();
        let mut candidates: Vec<(String, String, String, String)> = Vec::new();
        for id in provider_ids {
            if !seen.insert(id.as_str()) {
                continue;
            }
            let Ok([key_name, binding_name]) = Self::names(id) else {
                continue;
            };
            let Some(val) = current.get(&key_name).filter(|v| !v.trim().is_empty()) else {
                continue;
            };
            if current.contains_key(&binding_name) {
                continue;
            }
            let digest = compute_binding(id, val)?;
            candidates.push((key_name, binding_name, val.clone(), digest));
        }
        let this_round = std::cell::RefCell::new(Vec::<(String, String)>::new());
        let ever_written = std::cell::RefCell::new(HashSet::<String>::new());
        let verified_count = std::cell::Cell::new(0usize);
        with_credential_mutation(None, || {
            vault_rmw_verified(
                self.be,
                self.region,
                self.staging,
                |map| {
                    let mut written = this_round.borrow_mut();
                    written.clear();
                    if map
                        .get(ENDPOINT_BINDING_BACKFILL_WATERMARK_KEY)
                        .map(String::as_str)
                        == Some(ENDPOINT_BINDING_BACKFILL_WATERMARK_VALUE)
                    {
                        return;
                    }
                    let mut history = ever_written.borrow_mut();
                    for (key_name, binding_name, expected_key, digest) in &candidates {
                        if map.get(key_name) == Some(expected_key)
                            && !map.contains_key(binding_name)
                        {
                            map.insert(binding_name.clone(), digest.clone());
                            written.push((binding_name.clone(), digest.clone()));
                            history.insert(binding_name.clone());
                        }
                    }
                    map.insert(
                        ENDPOINT_BINDING_BACKFILL_WATERMARK_KEY.into(),
                        ENDPOINT_BINDING_BACKFILL_WATERMARK_VALUE.into(),
                    );
                },
                |map| {
                    let sealed = map
                        .get(ENDPOINT_BINDING_BACKFILL_WATERMARK_KEY)
                        .map(String::as_str)
                        == Some(ENDPOINT_BINDING_BACKFILL_WATERMARK_VALUE);
                    let ok = sealed
                        && this_round
                            .borrow()
                            .iter()
                            .all(|(binding_name, digest)| map.get(binding_name) == Some(digest));
                    if ok {
                        let history = ever_written.borrow();
                        let count = candidates
                            .iter()
                            .filter(|(_, binding_name, _, digest)| {
                                history.contains(binding_name)
                                    && map.get(binding_name) == Some(digest)
                            })
                            .count();
                        verified_count.set(count);
                    }
                    ok
                },
            )
        })?;
        Ok(verified_count.get())
    }

    pub(crate) fn replace(&self, id: &str, pair: [Option<&str>; 2]) -> Result<(), String> {
        let names = Self::names(id)?;
        let _guard = blob_lock();
        with_credential_mutation(None, || {
            vault_rmw_verified(
                self.be,
                self.region,
                self.staging,
                |map| {
                    for (name, value) in names.iter().zip(pair) {
                        match value {
                            Some(value) => {
                                map.insert(name.clone(), value.to_owned());
                            }
                            None => {
                                map.remove(name);
                            }
                        }
                    }
                },
                |map| {
                    names
                        .iter()
                        .zip(pair)
                        .all(|(name, value)| map.get(name).map(String::as_str) == value)
                },
            )
        })
    }
}

pub(crate) fn secret_set_sync(
    region: Region,
    staging: bool,
    key: &str,
    value: &str,
) -> Result<(), String> {
    let _g = blob_lock();
    let layout = blob_layout();
    with_credential_mutation(legacy_credential_epoch_dir(layout).as_deref(), || {
        secret_set_with(
            crate::isolated_test::active_secrets_backend(),
            layout,
            region,
            staging,
            key,
            value,
        )
    })
}

/// set 的布局分流实现。
/// ⚠️ backend 注入只覆盖 Unified 分支:Legacy 分支逐字保留 2026-10-21 前
/// 实现,直通 keychain_entry 系函数(load_blob_for_service /
/// write_blob_shards),不经 `be` —— fake 无法覆盖该分支,Legacy 行为由
/// Windows CI / 真机保障(2026-10-22 终审 Minor 3,修正此前「Legacy 可
/// 注入覆盖」的 overclaim)。
/// **调用方必须已持有 `SECRET_BLOB_LOCK`**(经 `blob_lock()`)。
fn secret_set_with(
    be: &dyn SecretsBackend,
    layout: BlobLayout,
    region: Region,
    staging: bool,
    key: &str,
    value: &str,
) -> Result<(), String> {
    if key.starts_with(ENDPOINT_BINDING_KEY_PREFIX) {
        return Err(ENDPOINT_BINDING_RESERVED_ERR.into());
    }
    if layout == BlobLayout::Unified {
        if key == PROXY_PASSWORD_KEY {
            // 写共享裸键并清掉全部旧 variant 副本(Unified 路径的迁移源),
            // 否则 delete 后旧副本会被下次迁移折回。
            return vault_rmw_verified(
                be,
                region,
                staging,
                |map| {
                    remove_proxy_variant_vault_copies(map);
                    map.insert(PROXY_PASSWORD_KEY.to_string(), value.to_string());
                },
                |map| {
                    map.get(PROXY_PASSWORD_KEY).map(String::as_str) == Some(value)
                        && has_no_proxy_variant_vault_copies(map)
                },
            )
            .map_err(|e| format!("keychain set {key}: {e}"));
        }
        let sk = vault_storage_key(region, staging, key);
        return vault_rmw_verified(
            be,
            region,
            staging,
            |map| {
                map.insert(sk.clone(), value.to_string());
            },
            |map| map.get(&sk).map(String::as_str) == Some(value),
        )
        .map_err(|e| format!("keychain set {key}: {e}"));
    }
    // ── Legacy 分支:2026-10-21 前 secret_set_sync 函数体逐字保留 ──
    let service = service_for_key(key, region, staging);
    let mut map = load_blob_for_service(service, true)?;
    map.insert(key.to_string(), value.to_string());
    write_blob_shards(service, &map).map_err(|e| format!("keychain set {key}: {e}"))?;
    if is_shared_secret_key(key) {
        // best-effort 清 variant 旧位(2026-10-07 前 profile key 存这里):
        // 失败仅留垃圾(共享侧已是权威),只记进程日志不阻断 set。
        // 用 load_blob_shards 而非 load_blob_migrating —— 这里只为删一个
        // key,不顺带触发 variant blob 的 legacy per-key 迁移写。
        // proxy password 的共享语义跨全部 variant,旧副本必须一并清掉。
        let variants: Vec<&'static str> = if key == PROXY_PASSWORD_KEY {
            all_variant_services().to_vec()
        } else {
            vec![keychain_service(region, staging)]
        };
        for variant in variants {
            match load_blob_shards(variant, true) {
                Ok(mut vmap) => {
                    if vmap.remove(key).is_some() {
                        if let Err(e) = persist_blob_after_removal(variant, &vmap, key) {
                            eprintln!("[secrets] stale variant copy of {key} cleanup failed (garbage only): {e}");
                        }
                    }
                }
                Err(e) => {
                    eprintln!("[secrets] variant blob read for stale cleanup of {key} failed: {e}")
                }
            }
        }
    }
    Ok(())
}

/// 2026-10-21 统一条目:锁与布局判定上移到这里(包装层),存储读写按
/// `BlobLayout` 分流 —— Unified(macOS)走 vault,Legacy(Windows)逐字
/// 保留 2026-10-21 前行为。
pub(crate) fn secret_delete_sync(region: Region, staging: bool, key: &str) -> Result<(), String> {
    let _g = blob_lock();
    let layout = blob_layout();
    with_credential_mutation(legacy_credential_epoch_dir(layout).as_deref(), || {
        secret_delete_with(
            crate::isolated_test::active_secrets_backend(),
            layout,
            region,
            staging,
            key,
        )
    })
}

/// delete 的布局分流实现。
/// ⚠️ backend 注入只覆盖 Unified 分支:Legacy 分支逐字保留 2026-10-21 前
/// 实现,直通 keychain_entry 系函数(profile_key 双命名空间 /
/// delete_key_in_namespace),不经 `be` —— fake 无法覆盖该分支,Legacy
/// 行为由 Windows CI / 真机保障(2026-10-22 终审 Minor 3,修正此前
/// 「Legacy 可注入覆盖」的 overclaim)。
/// **调用方必须已持有 `SECRET_BLOB_LOCK`**(经 `blob_lock()`)。
fn secret_delete_with(
    be: &dyn SecretsBackend,
    layout: BlobLayout,
    region: Region,
    staging: bool,
    key: &str,
) -> Result<(), String> {
    if key.starts_with(ENDPOINT_BINDING_KEY_PREFIX) {
        return Err(ENDPOINT_BINDING_RESERVED_ERR.into());
    }
    if layout == BlobLayout::Unified {
        let tx = VaultTransaction::begin(be)?;
        // 先通过版本闸再清理legacy旧位,未知schema必须零删除。
        load_vault_locked(&tx, region, staging, true)?;
        if key == PROXY_PASSWORD_KEY {
            // 共享语义跨全部 variant:清理全部旧 per-key 源与 vault 旧副本,
            // 否则任一 variant 下次启动的迁移会把已删密码折回。
            for service in all_variant_services() {
                if let Err(e) = be.delete(service, key) {
                    eprintln!(
                        "[vault] delete legacy per-key {key} from variant failed (migration retries): {e}"
                    );
                }
            }
            return vault_rmw_verified_locked(
                &tx,
                region,
                staging,
                |map| {
                    map.remove(PROXY_PASSWORD_KEY);
                    remove_proxy_variant_vault_copies(map);
                },
                |map| {
                    !map.contains_key(PROXY_PASSWORD_KEY) && has_no_proxy_variant_vault_copies(map)
                },
            );
        }
        // 2026-10-22 终审 Important 2b:补删 legacy per-key 旧位(迁移删
        // 旧失败的残留)。残留不清的话,vault 移除后下次迁移会把它
        // or_insert 回 vault —— 已删 key 复活。best-effort + warn:失败
        // 不阻断本次删除,迁移侧净空标记不置位(Important 2a)会在后续
        // 访问持续重试删除。profile key 的 per-key 旧位构造上不存在,
        // NoEntry 幂等无害。
        if let Err(e) = be.delete(keychain_service(region, staging), key) {
            eprintln!("[vault] delete legacy per-key {key} failed (migration retries): {e}");
        }
        let sk = vault_storage_key(region, staging, key);
        return vault_rmw_verified_locked(
            &tx,
            region,
            staging,
            |map| {
                map.remove(&sk);
            },
            |map| !map.contains_key(&sk),
        );
    }
    // ── Legacy 分支:2026-10-21 前 secret_delete_sync 函数体逐字保留 ──
    if is_shared_secret_key(key) {
        // 两个命名空间都删:共享侧照现有逻辑(含 legacy per-key 条目清理);
        // variant 侧清本版之前的旧位。两侧都执行,非 NoEntry 错误累积返回
        // (同 clear_tokens 模式)—— variant 侧静默放过会让下次读回退命中,
        // 把已删的 key 迁移复活。proxy password 共享语义跨全部 variant,
        // 只删当前 variant 会被其它 variant 的旧位复活。
        let mut first_err = delete_key_in_namespace(byok_keychain_service(), key).err();
        let variants: Vec<&'static str> = if key == PROXY_PASSWORD_KEY {
            all_variant_services().to_vec()
        } else {
            vec![keychain_service(region, staging)]
        };
        for variant in variants {
            if let Err(e) = delete_key_in_namespace(variant, key) {
                first_err.get_or_insert(e);
            }
        }
        return match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        };
    }
    delete_key_in_namespace(keychain_service(region, staging), key)
}

// ---------------------------------------------------------------------------
// auth 登录令牌存储(2026-10-21 统一条目;spec §4.2/§4.4)
// ---------------------------------------------------------------------------
//
// 2026-08-25 曾裁决 refresh_token 独立成条(「rotate / 401 compare-then-
// clear 路径复杂,合并会把 RMW 竞争引进 auth」)—— 本段作废该裁决:
// 进程内竞争由 SECRET_BLOB_LOCK 串行化(等价且优于旧两段式 —— keyring 本
// 无 CAS,旧 load → clear 的进程内窗口靠调用方 op_lock 兜底,现在
// clear_if_matches 在同一把锁内 read-compare-write);跨进程竞争由
// vault_rmw_verified 的 read-back 校验 + 有界重试收敛(2026-10-22
// master 复审 B1:整 item last-writer-wins 下「各写各的 `authv:<tag>`
// 前缀字段不相交」不构成保护,写单元是 item 不是字段);残留窗口与
// 语义见 vault_rmw_verified_core 注释。同一 variant 有 single-instance
// 插件保证单进程。

/// auth 登录令牌读(内部 API,不挂 IPC;auth_tauri 消费)。
/// Ok(None) = 未配置;Err = keychain 故障 —— 调用方必须区分(同旧
/// `load_refresh_token` 的 NoEntry vs 其他错误契约)。
/// Unified 特例(2026-10-22 三轮 review I-1):vault 无 token 但本轮迁移
/// 探测到 legacy refresh 源 unreadable(用户对旧 item 的 ACL 弹窗点
/// 「拒绝」)时返回 Err 而非 Ok(None) —— Ok(None) 会被映射成 NoEntry
/// 触发 no_entry_cleanup 登出,Err 映射 NoStorageAccess 走临时故障重试
/// 分支(恢复旧版「直读旧条目被拒 = 非 NoEntry 故障」的语义);下次访问
/// 迁移重试,允许后自动恢复登录。
pub(crate) fn auth_token_load(region: Region, staging: bool) -> Result<Option<String>, String> {
    let _g = blob_lock();
    auth_token_load_with(
        crate::isolated_test::active_secrets_backend(),
        blob_layout(),
        region,
        staging,
    )
}

fn auth_token_load_with(
    be: &dyn SecretsBackend,
    layout: BlobLayout,
    region: Region,
    staging: bool,
) -> Result<Option<String>, String> {
    match layout {
        BlobLayout::Unified => {
            let map = load_vault_with(be, region, staging, false)?;
            let sk = vault_storage_key(region, staging, LEGACY_AUTH_REFRESH_ACCOUNT);
            if let Some(v) = map.get(&sk) {
                // vault 有权威值:即使 legacy 源本轮 unreadable(残留旧条目
                // 读被拒)也照常返回 —— 旧条目值不劣于 vault 值的情形不存在
                // (折叠只 or_insert,且删旧失败残留的也是同一份死 token)。
                return Ok(Some(v.clone()));
            }
            if unified_refresh_unreadable(crate::auth_region::keychain_variant_tag(region, staging))
            {
                // 固定哨兵,不含任何 keychain 内容;调用方只需能区分 Err。
                return Err("keychain get refresh_token: legacy 条目读被拒(迁移重试中)".to_string());
            }
            Ok(None)
        }
        BlobLayout::Legacy => be.get(
            keychain_service(region, staging),
            LEGACY_AUTH_REFRESH_ACCOUNT,
        ),
    }
}

/// auth 登录令牌写(refresh rotate / 登录成功落盘)。
pub(crate) fn auth_token_store(region: Region, staging: bool, token: &str) -> Result<(), String> {
    let _g = blob_lock();
    let layout = blob_layout();
    with_credential_mutation(legacy_credential_epoch_dir(layout).as_deref(), || {
        auth_token_store_with(
            crate::isolated_test::active_secrets_backend(),
            layout,
            region,
            staging,
            token,
        )
    })
}

fn auth_token_store_with(
    be: &dyn SecretsBackend,
    layout: BlobLayout,
    region: Region,
    staging: bool,
    token: &str,
) -> Result<(), String> {
    match layout {
        BlobLayout::Unified => {
            let sk = vault_storage_key(region, staging, LEGACY_AUTH_REFRESH_ACCOUNT);
            vault_rmw_verified(
                be,
                region,
                staging,
                |map| {
                    map.insert(sk.clone(), token.to_string());
                },
                |map| map.get(&sk).map(String::as_str) == Some(token),
            )
        }
        BlobLayout::Legacy => be.set(
            keychain_service(region, staging),
            LEGACY_AUTH_REFRESH_ACCOUNT,
            token,
        ),
    }
}

/// auth 登录令牌删(登出 / 401 清理)。Unified:vault 移除字段 + 清
/// legacy 旧条目(迁移未跑或删失败的残留,幂等),legacy 删除失败累积
/// 返回;Legacy:删 refresh + access 两个条目,非 NoEntry 错误累积返回
/// (2026-08-04 clear_tokens 语义 —— 静默吞错会留死 token 假登出;
/// 2026-10-22 终审 Important 2b:Unified 对齐同一语义,且残留 legacy
/// 死 token 会被下次迁移 or_insert 回 vault 复活重放,与
/// clear_if_matches 的 I-1 防御同型)。
pub(crate) fn auth_token_clear(region: Region, staging: bool) -> Result<(), String> {
    let _g = blob_lock();
    let layout = blob_layout();
    with_credential_mutation(legacy_credential_epoch_dir(layout).as_deref(), || {
        auth_token_clear_with(
            crate::isolated_test::active_secrets_backend(),
            layout,
            region,
            staging,
        )
    })
}

fn auth_token_clear_with(
    be: &dyn SecretsBackend,
    layout: BlobLayout,
    region: Region,
    staging: bool,
) -> Result<(), String> {
    let variant = keychain_service(region, staging);
    match layout {
        BlobLayout::Unified => {
            let tx = VaultTransaction::begin(be)?;
            let sk = vault_storage_key(region, staging, LEGACY_AUTH_REFRESH_ACCOUNT);
            vault_rmw_verified_locked(
                &tx,
                region,
                staging,
                |map| {
                    map.remove(&sk);
                },
                |map| !map.contains_key(&sk),
            )?;
            let mut first_err: Option<String> = None;
            for account in [LEGACY_AUTH_ACCESS_ACCOUNT, LEGACY_AUTH_REFRESH_ACCOUNT] {
                if let Err(e) = be.delete(variant, account) {
                    first_err.get_or_insert(e);
                }
            }
            match first_err {
                Some(e) => Err(e),
                None => Ok(()),
            }
        }
        BlobLayout::Legacy => {
            let mut first_err: Option<String> = None;
            for account in [LEGACY_AUTH_ACCESS_ACCOUNT, LEGACY_AUTH_REFRESH_ACCOUNT] {
                if let Err(e) = be.delete(variant, account) {
                    first_err.get_or_insert(e);
                }
            }
            match first_err {
                Some(e) => Err(e),
                None => Ok(()),
            }
        }
    }
}

/// compare-then-clear(401 清理):只有当前存的仍是那个被拒的死 token 才
/// 清,返回是否已清。Unified 下同一把 SECRET_BLOB_LOCK 内
/// read-compare-write + read-back 校验(跨进程并发见
/// vault_rmw_verified_core);Legacy 退化为 load → compare → delete(与
/// 2026-10-21 前语义一致,keyring 无 CAS,跨进程 TOCTOU 残留窗口照
/// auth_tauri.rs 既有注释接受)。
pub(crate) fn auth_token_clear_if_matches(
    region: Region,
    staging: bool,
    rejected: &str,
) -> Result<bool, String> {
    let _g = blob_lock();
    auth_token_clear_if_matches_with(
        crate::isolated_test::active_secrets_backend(),
        blob_layout(),
        region,
        staging,
        rejected,
    )
}

fn auth_token_clear_if_matches_with(
    be: &dyn SecretsBackend,
    layout: BlobLayout,
    region: Region,
    staging: bool,
    rejected: &str,
) -> Result<bool, String> {
    match layout {
        BlobLayout::Unified => {
            let tx = VaultTransaction::begin(be)?;
            let map = load_vault_locked(&tx, region, staging, true)?;
            let sk = vault_storage_key(region, staging, LEGACY_AUTH_REFRESH_ACCOUNT);
            if map.get(&sk).map(String::as_str) != Some(rejected) {
                return Ok(false);
            }
            // read-back 校验语义 = 「死 token 已不在 vault」而非「键不在」:
            // 并发 rotate 写入的新 token(≠ rejected)必须存活(2026-10-22
            // master 复审 B1;与下方 Ok(false) 臂「vault 可能持有并发
            // rotate 的新 token」同一判断)。
            vault_rmw_verified_locked(
                &tx,
                region,
                staging,
                |map| {
                    if map.get(&sk).map(String::as_str) == Some(rejected) {
                        map.remove(&sk);
                    }
                },
                |map| map.get(&sk).map(String::as_str) != Some(rejected),
            )?;
            // 跨 boot 复活防御(2026-10-22 终审 I-1):匹配成立即证明任何
            // legacy 副本都是同一个死 token —— 升级首次迁移删旧条目失败
            // (新二进制删旧 cdhash 条目的 ACL 弹窗被拒)的残留若不清,下次
            // boot(新进程、净空标记为空)迁移会把它 or_insert 回 vault,
            // boot refresh 重放已吊销 token(并触发 family revoke 波及
            // 其他设备会话),每次启动循环一次。Ok(false) 臂不做此删:
            // vault 可能持有并发 rotate 的新 token。
            // 2026-10-22 终审 Important 2b:删除失败上抛而非静默 —— 残留
            // 会被下次迁移折回 vault,调用方按「清理失败」记 warn,后续
            // 401 周期重试(同 auth_token_clear 的累积返回语义)。
            // 2026-10-22 二审 Minor 2:access_token 遗留一并清(与
            // auth_token_clear 对称;无读点的纯垃圾,失败语义与上方
            // refresh_token 删除一致 —— 累积首个错误上抛)。
            let variant = keychain_service(region, staging);
            let mut first_err: Option<String> = None;
            for account in [LEGACY_AUTH_ACCESS_ACCOUNT, LEGACY_AUTH_REFRESH_ACCOUNT] {
                if let Err(e) = be.delete(variant, account) {
                    first_err.get_or_insert(e);
                }
            }
            match first_err {
                Some(e) => Err(e),
                None => Ok(true),
            }
        }
        BlobLayout::Legacy => {
            let variant = keychain_service(region, staging);
            if be.get(variant, LEGACY_AUTH_REFRESH_ACCOUNT)?.as_deref() != Some(rejected) {
                return Ok(false);
            }
            with_credential_mutation(be.vault_lock_root()?.as_deref(), || {
                auth_token_clear_with(be, layout, region, staging)?;
                Ok(true)
            })
        }
    }
}

// ---------------------------------------------------------------------------
// 供应商 OAuth token 独立存储(Phase 3 Task 1)
// ---------------------------------------------------------------------------
//
// 逻辑键 `llm_oauth_<provider_id>`(spec §6);与通用 secrets blob 完全
// 隔离:token 绝不并入 `secrets` / `secrets.N` 分片,通用 IPC
// secret_get/set/delete 也绝不读取本域(validate_secret_key 显式拒)。
// service namespace = **跨 variant 共享的 `com.kaya.byok`**(与 per-entry
// BYOK key 同 service,2026-10-17 主线裁决;路由决策点 `oauth_service`)。
// account 名与 BYOK key(`llm_api_key_*`)及通用 blob(`secrets` /
// `secrets.N`)互不相交,同 service 内并存无碰撞。
//
// 存储布局:
// - 非 Windows(macOS / Linux):单条目,account = `llm_oauth_<provider_id>`
//   (macOS Keychain 无 2560 字节限制,双 JWT 包一个条目放得下)。
// - Windows:generation manifest + chunk —— Credential Manager 单条
//   password 上限约 1280 个 UTF-16 单元,长双 JWT 包必超限。写入先写
//   新代号的全部分片、最后提交 manifest(唯一原子切换点);读取只认
//   manifest 指向的完整代(分片齐全 + 每片 SHA-256 匹配),不完整代
//   fail-closed;写入失败旧 manifest 未被覆盖 → 旧代仍可读。
//
// 隐私:token 只进 Keychain 与受限 Rust 内存 —— 不进库文件 / IPC / 日志 /
// 审计 / debug dump;错误消息零 token 片段(只有 account 名与 keychain
// 错误类别)。

/// OAuth token 逻辑键前缀(通用 IPC 显式拒收,见 validate_secret_key)。
const OAUTH_KEY_PREFIX: &str = "llm_oauth_";

/// 逻辑键 → keychain account 形态(`llm_oauth_<provider_id>`)。
fn oauth_account(provider_id: &str) -> String {
    format!("{OAUTH_KEY_PREFIX}{provider_id}")
}

/// provider_id 形状校验:非空 ≤ 64、`[a-z0-9_]`(模型库 v2 provider id
/// 为 `p_`+8hex,见 model_library::new_provider_id;无连字符的旧形态也
/// 兼容)。account 名由 provider_id 拼接,形状闸防怪字符注入。
fn validate_oauth_provider_id(provider_id: &str) -> Result<(), String> {
    let ok = !provider_id.is_empty()
        && provider_id.len() <= 64
        && provider_id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if ok {
        Ok(())
    } else {
        Err(format!(
            "oauth provider id must match ^[a-z0-9_]{{1,64}}$: {provider_id:?}"
        ))
    }
}

/// 存储模式(显式参数,不靠 cfg! 内联判断 —— 测试在 macOS host 上可
/// 覆盖 Windows 分代分支;生产按平台选,见 storage_mode)。
/// `pub(crate)`(Phase 3 Task 3,仅可见性):`_with` 编排的调用方要传它。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OAuthStorageMode {
    /// 单条目(macOS / Linux)。
    Single,
    /// 分代 manifest + 分片(Windows)。
    Generation,
}

/// OAuth token → keychain service(纯函数,路由决策点):**跨 variant 共享
/// 命名空间**(`auth_region::byok_keychain_service()` = "com.kaya.byok",
/// 与 per-entry BYOK key 同一 service,2026-10-17 主线裁决)。理由:统一
/// 模型库 `~/.kaya/model-library.json` 全 variant 共享,provider 的 OAuth
/// token 与其 api_key 是同一对象类别的凭据 —— variant 隔离会让共享库里
/// 的 provider 只在单个 variant 有凭据,另一 variant 的 resolve_bearer
/// 读不到(登录态不一致)。region / staging 刻意不参与路由(共享语义与
/// `byok_keychain_service` 同,调用方签名保留供 Task 3 传参)。功能未发布、
/// 无存量 token,不需要惰性迁移。
/// `pub(crate)`(Phase 3 Task 3 review round-1,仅可见性):provider_oauth 的
/// `KeychainFlowStore::production` 经它构造生产 keychain。
pub(crate) fn oauth_service(_region: Region, _staging: bool) -> &'static str {
    byok_keychain_service()
}

/// `pub(crate)`(Phase 3 Task 3 review round-1,仅可见性):同
/// `KeychainFlowStore::production`。
pub(crate) fn storage_mode() -> OAuthStorageMode {
    if cfg!(windows) {
        OAuthStorageMode::Generation
    } else {
        OAuthStorageMode::Single
    }
}

/// Windows 分片预算(UTF-16 单元):与通用 secrets 同口径(CRED 2560
/// 字节 ≈ 1280 单元,留余量取 1000)。
const OAUTH_CHUNK_BUDGET_CHARS: usize = 1000;

/// 分代槽位数(2):chunk account = `<base>.g<gen % 2>.<i>` —— 相邻两代
/// 落不同槽,写新代不动旧代分片;删除对两槽全量清扫,manifest 损坏也
/// 不残留不可达 token 分片(垃圾有界:2 槽 × 分片上界)。
const OAUTH_GENERATION_SLOTS: u64 = 2;

/// 槽内分片上界(防分区 bug / 手改 manifest 在 keychain 上死循环)。
/// 写入侧包上限(12 KiB)最多产生 13 片,16 留余量。
const MAX_OAUTH_CHUNKS: usize = 16;

/// token 包序列化上限(UTF-16 单元):超限 fail-closed 拒写。12 KiB ≈
/// 13 片上限 —— manifest 要塞进单条目(≤1000 单元),每片 SHA-256 hex
/// 66 字符,13 片 manifest ≈ 930 单元不超预算;真实双 JWT 包 2~5 KB,
/// 余量 2 倍以上。
const MAX_OAUTH_BUNDLE_CHARS: usize = 12 * 1024;

/// OAuth token 存储的进程内串行化:Windows 分代写是 read-manifest →
/// 写分片 → 提交 manifest 的多步序列,并发写同一 provider 会交错出
/// 「manifest 哈希对不上分片」的不可读代;读也取同一把锁,避免与在途
/// 写交错(旧代分片被清窗口)。
///
/// 与 `SECRET_BLOB_LOCK` 的关系是**单向锁序**(2026-10-22 #124 订正):
/// `OAUTH_TOKEN_LOCK` → `SECRET_BLOB_LOCK` 允许嵌取(Unified 布局的
/// `VaultOAuthKeychain` 正是在持前者时取后者),反向嵌取全仓不存在 ——
/// 与 `VaultOAuthKeychain` 段头注释的锁序声明一致。
///
/// ⚠️ **跨进程边界(2026-10-17 review M-3)**:本锁只在**进程内**生效。
/// token 命名空间自裁决起跨 variant 共享(com.kaya.byok),dev / prod 两个
/// variant 可并发运行并对同一 account 读写 —— 跨进程交错的可能结局:
/// ① 分代模式写交错 → manifest 与分片哈希不匹配 → 读取 fail-closed 报错
/// (下次写 / 删自愈);② 单条目模式 / 分代提交后 → 后写者胜(last-writer-
/// wins,两边都是完整合法包)。**绝不会静默读出错误值**(读取只认完整代
/// 的哈希校验,单条目整值原子替换)。Task 3 若需要更强保证,参考网关
/// owner.json 的跨进程互斥先例(gateway/config.rs)。
/// Unified 布局(macOS)的 vault 整 item RMW 另有 read-back 校验 +
/// 有界重试(2026-10-22 master 复审 B1),见 vault_rmw_verified_core。
static OAUTH_TOKEN_LOCK: Mutex<()> = Mutex::new(());

/// `pub(crate)`(Phase 3 Task 3,仅可见性):provider_auth 的测试 seam 与
/// 生产路径复用同一把进程内锁,行为零改。
pub(crate) fn oauth_lock() -> std::sync::MutexGuard<'static, ()> {
    OAUTH_TOKEN_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// keychain 最小面:真实实现走 keyring;测试注入内存 fake 覆盖分代编排
/// (写中断 / 不完整代 / 哈希篡改),macOS host 上可测 Windows 分支。
/// `pub(crate)`(Phase 3 Task 3,仅可见性):provider_auth 测试自建 fake
/// impl(本模块测试模块内的 `FakeOAuthKeychain` 不外露)。
pub(crate) trait OAuthKeychain {
    fn get(&self, account: &str) -> Result<Option<String>, String>;
    fn set(&self, account: &str, value: &str) -> Result<(), String>;
    fn delete(&self, account: &str) -> Result<(), String>;
    /// 与本后端绑定的跨进程 `vault-locks` 目录：
    /// 生产后端返回真实锁根以同时推进跨进程 `credential.gate-epoch`；
    /// 纯内存测试 fake 默认返回 `None`，仅推进进程内 `SECRET_CREDENTIAL_VERSION`，
    /// 避免并发单测误写当前进程 `$HOME/.kaya/vault-locks` 造成跨用例串扰。
    fn credential_epoch_dir(&self) -> Option<std::path::PathBuf> {
        None
    }
}

/// `pub(crate)`(Phase 3 Task 3,仅可见性;review round-1:字段同升 ——
/// provider_oauth 的 `KeychainFlowStore::production` 需要构造它)。
pub(crate) struct KeyringOAuthKeychain<'a> {
    pub(crate) service: &'a str,
}

impl OAuthKeychain for KeyringOAuthKeychain<'_> {
    fn credential_epoch_dir(&self) -> Option<std::path::PathBuf> {
        current_vault_locks_dir()
    }

    fn get(&self, account: &str) -> Result<Option<String>, String> {
        match keychain_entry(self.service, account)?.get_password() {
            Ok(v) => Ok(Some(v)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(format!("keychain get {account}: {e}")),
        }
    }

    fn set(&self, account: &str, value: &str) -> Result<(), String> {
        keychain_entry(self.service, account)?
            .set_password(value)
            .map_err(|e| format!("keychain set {account}: {e}"))
    }

    fn delete(&self, account: &str) -> Result<(), String> {
        match keychain_entry(self.service, account)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(format!("keychain delete {account}: {e}")),
        }
    }
}

/// Unified 布局的 OAuth 后端(2026-10-21,spec §4.5):`llm_oauth_<p_id>`
/// 作为字段存进 vault,macOS 单条目写整值原子替换,不存在半截代 ——
/// 分代 manifest 的 fail-closed 保证由「blob JSON 解析失败即整体不可读」
/// 等价承接(tolerate 语义同通用 blob)。首次读未命中时从旧独立条目
/// **按 provider 惰性迁移**(secret 层拿不到 provider 清单,无法枚举;
/// 语义同 2026-10-07 profile key 迁移:迁移写失败不丢已读值、下次重试;
/// 删旧失败仅留垃圾)。
///
/// 锁序(§4.4 铁律):调用方持 `OAUTH_TOKEN_LOCK`(oauth_token_*_sync /
/// KeychainFlowStore 路径)→ 本实现内部取 `SECRET_BLOB_LOCK`;两条锁链
/// 单向,全仓不存在反向嵌取。
pub(crate) struct VaultOAuthKeychain {
    pub(crate) be: Arc<dyn SecretsBackend + Send + Sync>,
    pub(crate) service: &'static str,
    pub(crate) region: Region,
    pub(crate) staging: bool,
}

impl OAuthKeychain for VaultOAuthKeychain {
    fn get(&self, account: &str) -> Result<Option<String>, String> {
        let _g = blob_lock();
        let tx = VaultTransaction::begin(self.be.as_ref())?;
        let map = load_vault_locked(&tx, self.region, self.staging, false)?;
        if let Some(v) = map.get(account) {
            return Ok(Some(v.clone()));
        }
        // vault 未命中:旧独立条目惰性迁移。
        match self.be.get(self.service, account)? {
            Some(v) => {
                // or_insert:vault 并发写入的同键新值优先(折叠语义同统一
                // 迁移);read-back 校验折叠键在场(2026-10-22 复审 B1)。
                let acct = account.to_string();
                let folded = v.clone();
                if let Err(e) = vault_rmw_verified_locked(
                    &tx,
                    self.region,
                    self.staging,
                    |map| {
                        map.entry(acct.clone()).or_insert_with(|| folded.clone());
                    },
                    |map| map.contains_key(&acct),
                ) {
                    // 值已读到,照常返回;写失败下次访问重试(不丢 secret)。
                    eprintln!("[oauth] vault 迁移写失败(下次访问重试): {e}");
                } else if let Err(e) = self.be.delete(self.service, account) {
                    // 2026-10-22 二审 Minor 1:删旧失败留 warn 痕迹(此前
                    // 静默)—— 残留若存续到登出之后,重启会经本惰性迁移
                    // 折回 vault,已登出 provider 恢复登录态(见
                    // docs/PRIVACY.md OAuth 已知边界)。
                    eprintln!("[oauth] legacy 独立条目迁移后删除失败(下次访问重试;若存续到登出后,重启可能恢复登录态): {e}");
                }
                Ok(Some(v))
            }
            None => Ok(None),
        }
    }

    fn set(&self, account: &str, value: &str) -> Result<(), String> {
        let _g = blob_lock();
        let tx = VaultTransaction::begin(self.be.as_ref())?;
        vault_rmw_verified_locked(
            &tx,
            self.region,
            self.staging,
            |map| {
                map.insert(account.to_string(), value.to_string());
            },
            |map| map.get(account).map(String::as_str) == Some(value),
        )?;
        // best-effort 清旧位(未迁移残留):失败仅留垃圾,vault 已是权威;
        // 留 warn 痕迹(2026-10-22 二审 Minor 1,同 get 迁移路径口径)。
        if let Err(e) = self.be.delete(self.service, account) {
            eprintln!("[oauth] legacy 旧位清理失败(仅垃圾,vault 已是权威): {e}");
        }
        Ok(())
    }

    fn delete(&self, account: &str) -> Result<(), String> {
        let _g = blob_lock();
        let tx = VaultTransaction::begin(self.be.as_ref())?;
        vault_rmw_verified_locked(
            &tx,
            self.region,
            self.staging,
            |map| {
                map.remove(account);
            },
            |map| !map.contains_key(account),
        )?;
        // 旧位同样删(幂等;退出登录 = token 材料彻底移除,两个位置都不留)。
        self.be.delete(self.service, account)
    }
}

/// 分片 account:`<base>.g<gen % 槽位数>.<index>`。
fn oauth_chunk_account(base: &str, gen: u64, index: usize) -> String {
    format!("{base}.g{}.{index}", gen % OAUTH_GENERATION_SLOTS)
}

/// Windows 分代 manifest(base account 单条目):代号 + 分片数 + 每片
/// SHA-256(hex)。**提交 manifest 是唯一原子切换点**。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct OAuthGenerationManifest {
    gen: u64,
    chunk_count: usize,
    sha256: Vec<String>,
}

fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// 把 token 包文本按 UTF-16 单元预算切片(纯函数):不劈开字符边界,
/// 每片 ≤ budget(单字符超预算时单独成片,预算恒大于 2 不会发生)。
fn partition_oauth_chunks(text: &str, budget: usize) -> Vec<String> {
    let mut chunks: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_units = 0usize;
    for ch in text.chars() {
        let u = ch.len_utf16();
        if cur_units + u > budget && !cur.is_empty() {
            chunks.push(std::mem::take(&mut cur));
            cur_units = 0;
        }
        cur.push(ch);
        cur_units += u;
    }
    if !cur.is_empty() || chunks.is_empty() {
        chunks.push(cur);
    }
    chunks
}

/// 由分片构建 manifest JSON(纯函数)。
fn build_oauth_manifest(gen: u64, chunks: &[String]) -> String {
    let manifest = OAuthGenerationManifest {
        gen,
        chunk_count: chunks.len(),
        sha256: chunks.iter().map(|c| sha256_hex(c)).collect(),
    };
    // 结构简单,序列化不可失败;真失败时 panic 比写坏代安全。
    serde_json::to_string(&manifest).expect("OAuthGenerationManifest 序列化不可失败")
}

/// manifest 形状闸(纯函数):坏 JSON / gen=0 / 分片数越界 / 哈希清单
/// 与分片数不一致 → Err(fail-closed)。**错误串是固定哨兵,绝不回显
/// 条目内容** —— serde 类型不匹配错误会把冒犯值原样打进消息(条目是
/// JSON 字符串时即整包 token),2026-10-17 review M-1。
fn parse_oauth_manifest(raw: &str) -> Result<OAuthGenerationManifest, String> {
    let manifest: OAuthGenerationManifest =
        serde_json::from_str(raw).map_err(|_| "oauth manifest 解析失败".to_string())?;
    if manifest.gen == 0 {
        return Err("oauth manifest gen 非法(0)".to_string());
    }
    if manifest.chunk_count == 0 || manifest.chunk_count > MAX_OAUTH_CHUNKS {
        return Err(format!(
            "oauth manifest 分片数非法: {}",
            manifest.chunk_count
        ));
    }
    if manifest.sha256.len() != manifest.chunk_count {
        return Err("oauth manifest 哈希清单与分片数不一致".to_string());
    }
    Ok(manifest)
}

/// 校验一代的完整性与哈希(纯函数):分片齐全(无 None)+ 逐片 SHA-256
/// 匹配,拼回完整文本;任何缺失 / 不匹配 → Err(fail-closed,绝不部分
/// 拼接)。
fn assemble_oauth_generation(
    manifest: &OAuthGenerationManifest,
    chunks: &[Option<String>],
) -> Result<String, String> {
    if chunks.len() != manifest.chunk_count {
        return Err("oauth 分片数不匹配".to_string());
    }
    let mut out = String::new();
    for (i, slot) in chunks.iter().enumerate() {
        let chunk = slot
            .as_deref()
            .ok_or_else(|| format!("oauth 分片缺失: index {i}"))?;
        if sha256_hex(chunk) != manifest.sha256[i] {
            return Err(format!("oauth 分片哈希不匹配: index {i}"));
        }
        out.push_str(chunk);
    }
    Ok(out)
}

/// 写入编排(两种模式)。Generation:先写新代号全部分片,最后提交
/// manifest;提交后才 best-effort 清旧代分片(失败仅留垃圾,垃圾有界
/// 且下次删除全扫)。任何一步失败旧 manifest 未被覆盖 → 旧代仍可读。
fn oauth_write_impl(
    kc: &dyn OAuthKeychain,
    base: &str,
    mode: OAuthStorageMode,
    text: &str,
) -> Result<(), String> {
    match mode {
        OAuthStorageMode::Single => kc.set(base, text),
        OAuthStorageMode::Generation => {
            // 旧 manifest 不可读(缺失 / 损坏)按 None:代号从 1 起重来,
            // 旧内容本就是不可读代,覆写无损失。keychain I/O 错误上抛
            // (不读旧状态就不敢写,避免盖掉可能可读的当前代槽位)。
            let old_gen = kc
                .get(base)?
                .and_then(|raw| parse_oauth_manifest(&raw).ok())
                .map(|m| m.gen);
            let gen = old_gen.map_or(1, |g| g + 1);
            let chunks = partition_oauth_chunks(text, OAUTH_CHUNK_BUDGET_CHARS);
            if chunks.len() > MAX_OAUTH_CHUNKS {
                return Err(format!("oauth token 包分片数超上限: {}", chunks.len()));
            }
            for (i, chunk) in chunks.iter().enumerate() {
                kc.set(&oauth_chunk_account(base, gen, i), chunk)?;
            }
            kc.set(base, &build_oauth_manifest(gen, &chunks))?;
            if let Some(old) = old_gen {
                for i in 0..MAX_OAUTH_CHUNKS {
                    if let Err(e) = kc.delete(&oauth_chunk_account(base, old, i)) {
                        eprintln!("[oauth] 旧代分片清理失败(仅垃圾,manifest 已提交): {e}");
                        break;
                    }
                }
            }
            Ok(())
        }
    }
}

/// 读取编排(两种模式)。Generation:manifest → 按代号读分片 → 完整性与
/// 哈希校验;manifest 缺失 = 未配置(None);其余损坏一律 Err。
fn oauth_read_impl(
    kc: &dyn OAuthKeychain,
    base: &str,
    mode: OAuthStorageMode,
) -> Result<Option<String>, String> {
    match mode {
        OAuthStorageMode::Single => kc.get(base),
        OAuthStorageMode::Generation => {
            let Some(raw) = kc.get(base)? else {
                return Ok(None);
            };
            let manifest = parse_oauth_manifest(&raw)?;
            let mut chunks = Vec::with_capacity(manifest.chunk_count);
            for i in 0..manifest.chunk_count {
                chunks.push(kc.get(&oauth_chunk_account(base, manifest.gen, i))?);
            }
            assemble_oauth_generation(&manifest, &chunks).map(Some)
        }
    }
}

/// 删除编排(两种模式)。Generation:两槽 × 分片上界全量清扫,随后
/// **manifest 无论分片删除是否失败都会被删**(错误累积返回)—— 退出登录
/// = token 材料彻底移除,manifest 一旦不在,读取即 None(fail-closed 的
/// 「未配置」,不是 Err);某片删除失败残留的不可达分片由**下次删除的全量
/// 清扫**兜底(两槽全扫,不依赖 manifest 推断代号)。
fn oauth_delete_impl(
    kc: &dyn OAuthKeychain,
    base: &str,
    mode: OAuthStorageMode,
) -> Result<(), String> {
    match mode {
        OAuthStorageMode::Single => kc.delete(base),
        OAuthStorageMode::Generation => {
            let mut first_err: Option<String> = None;
            for slot in 0..OAUTH_GENERATION_SLOTS {
                for i in 0..MAX_OAUTH_CHUNKS {
                    if let Err(e) = kc.delete(&oauth_chunk_account(base, slot, i)) {
                        first_err.get_or_insert(e);
                    }
                }
            }
            if let Err(e) = kc.delete(base) {
                first_err.get_or_insert(e);
            }
            match first_err {
                Some(e) => Err(e),
                None => Ok(()),
            }
        }
    }
}

/// `pub(crate)`(Phase 3 Task 3,仅可见性):provider_auth 测试经它注入
/// 内存 fake keychain 走同一份读取编排(分片 / 校验 / 固定哨兵)。
pub(crate) fn oauth_token_get_with(
    kc: &dyn OAuthKeychain,
    provider_id: &str,
    mode: OAuthStorageMode,
) -> Result<Option<OAuthTokenBundle>, String> {
    validate_oauth_provider_id(provider_id)?;
    let raw = oauth_read_impl(kc, &oauth_account(provider_id), mode)?;
    match raw {
        None => Ok(None),
        Some(text) => {
            // 固定哨兵,绝不回显条目内容(serde 类型不匹配错误会把冒犯
            // 值打进消息;2026-10-17 review M-1,有测试锁死)。
            let bundle: OAuthTokenBundle =
                serde_json::from_str(&text).map_err(|_| "oauth token 包解析失败".to_string())?;
            bundle.validate()?;
            Ok(Some(bundle))
        }
    }
}

/// `pub(crate)`(Phase 3 Task 3,仅可见性):provider_auth 测试注入。
pub(crate) fn oauth_token_set_with(
    kc: &dyn OAuthKeychain,
    provider_id: &str,
    mode: OAuthStorageMode,
    bundle: &OAuthTokenBundle,
) -> Result<(), String> {
    validate_oauth_provider_id(provider_id)?;
    bundle.validate()?;
    // 同 parse 侧口径:错误串固定哨兵,不回显内容(序列化本不该失败,
    // 这行是防御;统一口径防将来字段变化引入内容回显)。
    let text = serde_json::to_string(bundle).map_err(|_| "oauth token 包序列化失败".to_string())?;
    let units = text.encode_utf16().count();
    if units > MAX_OAUTH_BUNDLE_CHARS {
        return Err(format!(
            "oauth token 包超上限({units} > {MAX_OAUTH_BUNDLE_CHARS} UTF-16 单元),拒绝写入"
        ));
    }
    with_credential_mutation(kc.credential_epoch_dir().as_deref(), || {
        oauth_write_impl(kc, &oauth_account(provider_id), mode, &text)
    })
}

/// `pub(crate)`(Phase 3 Task 3,仅可见性):provider_auth 测试注入。
pub(crate) fn oauth_token_delete_with(
    kc: &dyn OAuthKeychain,
    provider_id: &str,
    mode: OAuthStorageMode,
) -> Result<(), String> {
    validate_oauth_provider_id(provider_id)?;
    with_credential_mutation(kc.credential_epoch_dir().as_deref(), || {
        oauth_delete_impl(kc, &oauth_account(provider_id), mode)
    })
}

/// OAuth token 读(内部 API,不挂命令;Task 3 的 resolver 消费)。
/// 未配置 = Ok(None);manifest / 分片损坏、不完整代、包非法 =
/// Err(fail-closed,绝不部分返回)。错误消息零 token 片段。
#[cfg_attr(not(test), allow(dead_code))] // Task 3 resolver/命令消费;本任务先立接口
pub(crate) fn oauth_token_get_sync(
    region: Region,
    staging: bool,
    provider_id: &str,
) -> Result<Option<OAuthTokenBundle>, String> {
    let _g = oauth_lock();
    match blob_layout() {
        BlobLayout::Unified => oauth_token_get_with(
            &VaultOAuthKeychain {
                be: crate::isolated_test::active_secrets_backend_arc(),
                service: oauth_service(region, staging),
                region,
                staging,
            },
            provider_id,
            OAuthStorageMode::Single,
        ),
        BlobLayout::Legacy => oauth_token_get_with(
            &KeyringOAuthKeychain {
                service: oauth_service(region, staging),
            },
            provider_id,
            storage_mode(),
        ),
    }
}

/// OAuth token 写(内部 API;Task 2/3 登录 / refresh 成功后落盘)。
/// 超上限 / 非法包 fail-closed 拒写,且不破坏已存旧包。
#[cfg_attr(not(test), allow(dead_code))] // Task 3 resolver/命令消费;本任务先立接口
pub(crate) fn oauth_token_set_sync(
    region: Region,
    staging: bool,
    provider_id: &str,
    bundle: &OAuthTokenBundle,
) -> Result<(), String> {
    let _g = oauth_lock();
    match blob_layout() {
        BlobLayout::Unified => oauth_token_set_with(
            &VaultOAuthKeychain {
                be: crate::isolated_test::active_secrets_backend_arc(),
                service: oauth_service(region, staging),
                region,
                staging,
            },
            provider_id,
            OAuthStorageMode::Single,
            bundle,
        ),
        BlobLayout::Legacy => oauth_token_set_with(
            &KeyringOAuthKeychain {
                service: oauth_service(region, staging),
            },
            provider_id,
            storage_mode(),
            bundle,
        ),
    }
}

/// OAuth token 删(内部 API)。Windows 两槽全量清扫,零残留。
///
/// **现消费方 = 本模块测试**:生产的退出登录 / provider 删除改走
/// `provider_oauth::KeychainFlowStore::revoke`(`oauth_token_delete_with` +
/// 调用方持 `oauth_lock`,与提交臂的 persist / cleanup 同锁域;
/// review round-1 I-1b)。本函数保留为 `_sync` 形态的测试与将来可能的
/// 同步调用点,靠下方 `allow(dead_code)` 保持非 test 构建无警告。
#[cfg_attr(not(test), allow(dead_code))] // 现消费方 = 测试;生产删除走 revoke 路径
pub(crate) fn oauth_token_delete_sync(
    region: Region,
    staging: bool,
    provider_id: &str,
) -> Result<(), String> {
    let _g = oauth_lock();
    match blob_layout() {
        BlobLayout::Unified => oauth_token_delete_with(
            &VaultOAuthKeychain {
                be: crate::isolated_test::active_secrets_backend_arc(),
                service: oauth_service(region, staging),
                region,
                staging,
            },
            provider_id,
            OAuthStorageMode::Single,
        ),
        BlobLayout::Legacy => oauth_token_delete_with(
            &KeyringOAuthKeychain {
                service: oauth_service(region, staging),
            },
            provider_id,
            storage_mode(),
        ),
    }
}

#[cfg(test)]
pub(crate) fn secret_get_in_vault_for_test(
    be: &dyn SecretsBackend,
    region: Region,
    staging: bool,
    key: &str,
) -> Result<Option<String>, String> {
    let _g = blob_lock();
    secret_get_with(be, BlobLayout::Unified, region, staging, key)
}

#[cfg(test)]
pub(crate) fn secret_set_in_vault_for_test(
    be: &dyn SecretsBackend,
    region: Region,
    staging: bool,
    key: &str,
    value: &str,
) -> Result<(), String> {
    let _g = blob_lock();
    secret_set_with(be, BlobLayout::Unified, region, staging, key, value)
}

#[cfg(test)]
pub(crate) fn secret_delete_in_vault_for_test(
    be: &dyn SecretsBackend,
    region: Region,
    staging: bool,
    key: &str,
) -> Result<(), String> {
    let _g = blob_lock();
    secret_delete_with(be, BlobLayout::Unified, region, staging, key)
}

#[tauri::command]
pub async fn secret_get(
    state: State<'_, AuthState>,
    key: String,
) -> Result<Option<String>, String> {
    validate_public_secret_key(&key)?;
    let staging = state.staging.load(Ordering::Relaxed);
    let region = state.region();
    tokio::task::spawn_blocking(move || {
        let read = || secret_get_sync(region, staging, &key);
        if let Some(id) = key
            .strip_prefix("llm_api_key_")
            .filter(|id| id.starts_with("p_"))
        {
            crate::model_library::read_credential_for_provider_id(
                &crate::model_library::store_path()?,
                id,
                |provider| {
                    crate::model_library::keychain_store(region, staging)
                        .get_for_provider_locked(provider)
                },
            )
        } else {
            read() // legacy m_* 与其它 secret 域沿用原读取/迁移契约。
        }
    })
    .await
    .map_err(|e| format!("keychain get join: {e}"))?
}

#[tauri::command]
pub async fn secret_set(
    state: State<'_, AuthState>,
    key: String,
    value: String,
) -> Result<(), String> {
    validate_public_secret_write_key(&key)?;
    let staging = state.staging.load(Ordering::Relaxed);
    let region = state.region();
    tokio::task::spawn_blocking(move || secret_set_sync(region, staging, &key, &value))
        .await
        .map_err(|e| format!("keychain set join: {e}"))?
}

#[tauri::command]
pub async fn secret_delete(state: State<'_, AuthState>, key: String) -> Result<(), String> {
    validate_public_secret_write_key(&key)?;
    let staging = state.staging.load(Ordering::Relaxed);
    let region = state.region();
    tokio::task::spawn_blocking(move || secret_delete_sync(region, staging, &key))
        .await
        .map_err(|e| format!("keychain delete join: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shard_partition_splits_over_budget_and_round_trips() {
        // 2026-09-11(M2):多条长 per-profile key 必须被切成多片,且每片
        // 序列化长度 ≤ 预算(Windows Credential Manager 上限的余量)。
        let mut map = HashMap::new();
        map.insert("llm_api_key".to_string(), "k".repeat(100));
        for i in 0..20 {
            map.insert(format!("llm_api_key_m_{i:08x}"), "v".repeat(200));
        }
        let shards = partition_blob_shards(&map, SECRETS_SHARD_BUDGET_CHARS);
        assert!(shards.len() > 1, "should split, got {}", shards.len());
        for s in &shards {
            let len = serialize_blob(s).encode_utf16().count();
            assert!(
                len <= SECRETS_SHARD_BUDGET_CHARS,
                "shard over budget: {len}"
            );
        }
        // 合并回原 map 无损。
        let merged: HashMap<String, String> = shards.into_iter().flatten().collect();
        assert_eq!(merged, map);
    }

    #[test]
    fn shard_partition_single_small_map_is_one_shard() {
        let mut map = HashMap::new();
        map.insert("llm_api_key".to_string(), "sk-x".to_string());
        assert_eq!(
            partition_blob_shards(&map, SECRETS_SHARD_BUDGET_CHARS).len(),
            1
        );
    }

    #[test]
    fn shard_account_names_are_stable() {
        // 分片 0 沿用旧 account 名 —— 升级用户已存的单条目 blob 直接当
        // 分片 0 读出,向后兼容。
        assert_eq!(shard_account(0), SECRETS_BLOB_ACCOUNT);
        assert_eq!(shard_account(1), "secrets.1");
        assert_eq!(shard_account(7), "secrets.7");
    }

    /// key 校验白名单契约:本任务需要的键必须放行(前端
    /// src/lib/secrets.ts 的常量与此一一对应,改任一侧两侧都要改;
    /// channel_* 两项由 Task 7 的 IM channel 追加)。
    #[test]
    fn validate_secret_key_accepts_whitelisted_keys() {
        assert!(validate_secret_key("llm_api_key").is_ok());
        assert!(validate_secret_key("search_api_key_tavily").is_ok());
        // 2026-08-21 IM channel(Task 7):渠道凭据 key,由 Rust 侧
        // channel_start 按 kind 自取,不经前端传回。
        assert!(validate_secret_key("channel_feishu_app_secret").is_ok());
        assert!(validate_secret_key("channel_wecom_secret").is_ok());
    }

    #[test]
    fn provider_binding_is_internal_and_survives_vault_roundtrip() {
        let be = crate::isolated_test::InMemorySecretsBackend::default();
        let vault = ProviderVault {
            be: &be,
            region: Region::Cn,
            staging: false,
        };
        let id = "p_1234abcd";
        let [key, binding] = ProviderVault::names(id).unwrap();
        assert!(validate_public_secret_key(&key).is_ok());
        assert!(validate_public_secret_write_key(&key).is_err());
        assert!(validate_public_secret_key(&binding).is_err());
        assert!(validate_public_secret_write_key(&binding).is_err());
        assert!(validate_public_secret_key(ENDPOINT_BINDING_BACKFILL_WATERMARK_KEY).is_err());
        assert!(validate_public_secret_write_key(ENDPOINT_BINDING_BACKFILL_WATERMARK_KEY).is_err());
        assert!(is_vault_key(ENDPOINT_BINDING_BACKFILL_WATERMARK_KEY));
        assert!(!is_provider_api_key(
            ENDPOINT_BINDING_BACKFILL_WATERMARK_KEY
        ));
        assert!(!is_provider_api_key(&binding));
        assert!(validate_public_secret_write_key("llm_api_key").is_ok());
        assert!(validate_public_secret_write_key("llm_api_key_m_1234abcd").is_ok());
        vault
            .replace(id, [Some("synthetic"), Some("proof")])
            .unwrap();
        let other = ProviderVault {
            region: Region::Intl,
            staging: true,
            ..vault
        };
        let [value, proof] = other.read(id).unwrap();
        assert!(value.as_deref() == Some("synthetic") && proof.as_deref() == Some("proof"));
        other.replace(id, [None, None]).unwrap();
        assert!(vault.read(id).unwrap().iter().all(Option::is_none));
    }

    #[test]
    fn secret_with_rejects_internal_endpoint_binding_slots_and_parse_vault_filters_junk() {
        let be = crate::isolated_test::InMemorySecretsBackend::default();
        let vault = ProviderVault {
            be: &be,
            region: Region::Cn,
            staging: false,
        };
        let id = "p_1234abcd";
        let [_key, binding] = ProviderVault::names(id).unwrap();
        assert!(!vault.is_backfill_done().unwrap());
        vault.replace(id, [Some("sk-victim"), None]).unwrap();
        assert_eq!(
            vault
                .backfill_missing_bindings(&[id.to_string()], |_, _| Ok("digest-v1".into()))
                .unwrap(),
            1
        );
        assert!(vault.is_backfill_done().unwrap());

        let reserved_keys = [
            ENDPOINT_BINDING_BACKFILL_WATERMARK_KEY,
            binding.as_str(),
            "llm_api_key_:junk",
        ];
        for reserved in reserved_keys {
            assert!(
                !is_llm_profile_key(reserved),
                "internal slot must not match is_llm_profile_key: {reserved}"
            );
            assert!(
                !is_shared_secret_key(reserved),
                "internal slot must not match is_shared_secret_key: {reserved}"
            );
            assert!(validate_public_secret_key(reserved).is_err());
            assert!(validate_public_secret_write_key(reserved).is_err());
            for layout in [BlobLayout::Unified, BlobLayout::Legacy] {
                let _g = blob_lock();
                assert_eq!(
                    secret_get_with(&be, layout, Region::Cn, false, reserved).unwrap_err(),
                    "secret key reserved for internal endpoint binding",
                    "secret_get_with must reject {reserved} on {layout:?}"
                );
                assert_eq!(
                    secret_set_with(&be, layout, Region::Cn, false, reserved, "evil").unwrap_err(),
                    "secret key reserved for internal endpoint binding",
                    "secret_set_with must reject {reserved} on {layout:?}"
                );
                assert_eq!(
                    secret_delete_with(&be, layout, Region::Cn, false, reserved).unwrap_err(),
                    "secret key reserved for internal endpoint binding",
                    "secret_delete_with must reject {reserved} on {layout:?}"
                );
            }
        }

        // 拒收后原有绑定与水位必须完好无损。
        let state = vault.read_state(id).unwrap();
        assert_eq!(state.key.as_deref(), Some("sk-victim"));
        assert_eq!(state.binding.as_deref(), Some("digest-v1"));
        assert!(state.backfill_done);

        // parse_vault 必须保留合法绑定与水位，同时滤除畸形 llm_api_key_:* 与含冒号垃圾键。
        let raw = format!(
            r#"{{"llm_api_key_{id}":"sk-1","{binding}":"digest-v1","{ENDPOINT_BINDING_BACKFILL_WATERMARK_KEY}":"1","llm_api_key_:junk":"x","llm_api_key_:endpoint_v1:m_1234abcd":"y","llm_api_key_:endpoint_v1:bad":"z","llm_api_key_foo:bar":"w"}}"#
        );
        let parsed = parse_vault(&raw).unwrap();
        assert_eq!(
            parsed.get(&format!("llm_api_key_{id}")).map(String::as_str),
            Some("sk-1")
        );
        assert_eq!(parsed.get(&binding).map(String::as_str), Some("digest-v1"));
        assert_eq!(
            parsed
                .get(ENDPOINT_BINDING_BACKFILL_WATERMARK_KEY)
                .map(String::as_str),
            Some("1")
        );
        assert!(!parsed.contains_key("llm_api_key_:junk"));
        assert!(!parsed.contains_key("llm_api_key_:endpoint_v1:m_1234abcd"));
        assert!(!parsed.contains_key("llm_api_key_:endpoint_v1:bad"));
        assert!(!parsed.contains_key("llm_api_key_foo:bar"));
        assert!(is_vault_key(&binding));
        assert!(is_vault_key(ENDPOINT_BINDING_BACKFILL_WATERMARK_KEY));
        assert!(!is_vault_key("llm_api_key_:junk"));
        assert!(!is_vault_key("llm_api_key_:endpoint_v1:m_1234abcd"));
        assert!(!is_vault_key("llm_api_key_foo:bar"));
    }

    #[test]
    fn provider_vault_backfill_only_fills_missing_bindings_and_keeps_existing() {
        let be = crate::isolated_test::InMemorySecretsBackend::default();
        let vault = ProviderVault {
            be: &be,
            region: Region::Cn,
            staging: false,
        };
        let legacy_id = "p_11111111";
        let existing_id = "p_22222222";
        let missing_id = "p_33333333";
        vault.replace(legacy_id, [Some("k1"), None]).unwrap();
        vault
            .replace(existing_id, [Some("k2"), Some("existing_digest")])
            .unwrap();

        let ids = vec![
            legacy_id.to_string(),
            existing_id.to_string(),
            missing_id.to_string(),
            legacy_id.to_string(),
        ];
        let count = vault
            .backfill_missing_bindings(&ids, |id, key| Ok(format!("digest:{id}:{key}")))
            .unwrap();
        assert_eq!(count, 1);

        let [k1, b1] = vault.read(legacy_id).unwrap();
        assert_eq!(k1.as_deref(), Some("k1"));
        assert_eq!(b1.as_deref(), Some("digest:p_11111111:k1"));

        let [k2, b2] = vault.read(existing_id).unwrap();
        assert_eq!(k2.as_deref(), Some("k2"));
        assert_eq!(b2.as_deref(), Some("existing_digest"));

        assert!(vault.read(missing_id).unwrap().iter().all(Option::is_none));

        // 幂等性与水位封存：再次回填应零写入并返回 Ok(0)，且水位后新出现的无绑定 p_* 密钥不得自动签发。
        assert!(vault.read_state(legacy_id).unwrap().backfill_done);
        let second = vault
            .backfill_missing_bindings(&ids, |_, _| panic!("should not recompute when bound"))
            .unwrap();
        assert_eq!(second, 0);

        let late_id = "p_44444444";
        vault.replace(late_id, [Some("k4"), None]).unwrap();
        let late_ids = vec![late_id.to_string()];
        let after_watermark = vault
            .backfill_missing_bindings(&late_ids, |_, _| {
                panic!("should not backfill after watermark is sealed")
            })
            .unwrap();
        assert_eq!(after_watermark, 0);
        let late_state = vault.read_state(late_id).unwrap();
        assert_eq!(late_state.key.as_deref(), Some("k4"));
        assert_eq!(late_state.binding, None);
        assert!(late_state.backfill_done);
    }

    #[test]
    fn provider_vault_backfill_seals_watermark_for_orphan_and_skips_empty_vault() {
        let empty_be = crate::isolated_test::InMemorySecretsBackend::default();
        let empty_vault = ProviderVault {
            be: &empty_be,
            region: Region::Cn,
            staging: false,
        };
        assert_eq!(
            empty_vault
                .backfill_missing_bindings(&[], |_, _| panic!("unexpected compute"))
                .unwrap(),
            0
        );
        assert!(
            empty_be
                .get(byok_keychain_service(), VAULT_ACCOUNT)
                .unwrap()
                .is_none(),
            "空 vault 不得提前创建钥匙串条目"
        );
        assert!(!empty_vault.is_backfill_done().unwrap());

        // 仅含 authv / OAuth / proxy 密码（无任何 llm_api_key_*）时必须零写入且不封存水位。
        let non_byok_be = crate::isolated_test::InMemorySecretsBackend::default();
        let non_byok_raw = r#"{"__kaya_vault_schema":"1","authv:cn:refresh_token":"rt-1","llm_oauth_p_55555555":"{}","proxy_password":"pw"}"#;
        non_byok_be
            .set(byok_keychain_service(), VAULT_ACCOUNT, non_byok_raw)
            .unwrap();
        let non_byok_vault = ProviderVault {
            be: &non_byok_be,
            region: Region::Cn,
            staging: false,
        };
        assert_eq!(
            non_byok_vault
                .backfill_missing_bindings(&[], |_, _| panic!("non-byok must not compute"))
                .unwrap(),
            0
        );
        assert_eq!(
            non_byok_be
                .get(byok_keychain_service(), VAULT_ACCOUNT)
                .unwrap()
                .as_deref(),
            Some(non_byok_raw),
            "仅含 authv/oauth/proxy 时不得写入 vault"
        );
        assert!(!non_byok_vault.is_backfill_done().unwrap());

        // 无 p_* 键但存在遗留 m_* 键时必须封存一次性水位，阻止后续 v1 降级自动签发绑定。
        let leftover_m_be = crate::isolated_test::InMemorySecretsBackend::default();
        secret_set_in_vault_for_test(
            &leftover_m_be,
            Region::Cn,
            false,
            "llm_api_key_m_deadbeef",
            "sk-legacy-m",
        )
        .unwrap();
        let leftover_m_vault = ProviderVault {
            be: &leftover_m_be,
            region: Region::Cn,
            staging: false,
        };
        assert_eq!(
            leftover_m_vault
                .backfill_missing_bindings(&[], |_, _| panic!("leftover m_* not in ids"))
                .unwrap(),
            0
        );
        assert!(
            leftover_m_vault.is_backfill_done().unwrap(),
            "仅存在遗留 m_* 键时仍须封存一次性水位"
        );

        let orphan_be = crate::isolated_test::InMemorySecretsBackend::default();
        let orphan_vault = ProviderVault {
            be: &orphan_be,
            region: Region::Cn,
            staging: false,
        };
        orphan_vault
            .replace("p_55555555", [Some("k-orphan"), None])
            .unwrap();
        assert_eq!(
            orphan_vault
                .backfill_missing_bindings(&[], |_, _| panic!("orphan not in ids"))
                .unwrap(),
            0
        );
        let state = orphan_vault.read_state("p_55555555").unwrap();
        assert!(
            state.backfill_done,
            "存在存量 p_* 键但本次无可回填供应商时仍须封存一次性水位"
        );
        assert_eq!(state.binding, None);
    }

    #[test]
    fn provider_vault_backfill_counts_all_bindings_across_rmw_retries() {
        struct PartialDropFirstWriteBackend {
            inner: crate::isolated_test::InMemorySecretsBackend,
            dropped_once: std::sync::atomic::AtomicBool,
        }
        impl SecretsBackend for PartialDropFirstWriteBackend {
            fn vault_lock_root(&self) -> Result<Option<std::path::PathBuf>, String> {
                self.inner.vault_lock_root()
            }
            fn get(&self, service: &str, account: &str) -> Result<Option<String>, String> {
                self.inner.get(service, account)
            }
            fn set(&self, service: &str, account: &str, value: &str) -> Result<(), String> {
                if service == byok_keychain_service()
                    && account == VAULT_ACCOUNT
                    && !self
                        .dropped_once
                        .swap(true, std::sync::atomic::Ordering::SeqCst)
                {
                    let mut map: HashMap<String, String> = serde_json::from_str(value).unwrap();
                    map.remove("llm_api_key_:endpoint_v1:p_66666667");
                    map.remove(ENDPOINT_BINDING_BACKFILL_WATERMARK_KEY);
                    return self
                        .inner
                        .set(service, account, &serde_json::to_string(&map).unwrap());
                }
                self.inner.set(service, account, value)
            }
            fn delete(&self, service: &str, account: &str) -> Result<(), String> {
                self.inner.delete(service, account)
            }
        }

        let be = PartialDropFirstWriteBackend {
            inner: crate::isolated_test::InMemorySecretsBackend::default(),
            dropped_once: std::sync::atomic::AtomicBool::new(false),
        };
        let vault = ProviderVault {
            be: &be,
            region: Region::Cn,
            staging: false,
        };
        vault.replace("p_66666666", [Some("k1"), None]).unwrap();
        vault.replace("p_66666667", [Some("k2"), None]).unwrap();
        let ids = vec!["p_66666666".to_string(), "p_66666667".to_string()];
        let count = vault
            .backfill_missing_bindings(&ids, |id, key| Ok(format!("digest:{id}:{key}")))
            .unwrap();
        assert_eq!(
            count, 2,
            "多轮 vault_rmw_verified 重放后仍须统计本事务新增的全部绑定数"
        );
        assert!(vault.read_state("p_66666666").unwrap().backfill_done);
        assert_eq!(
            vault.read("p_66666666").unwrap()[1].as_deref(),
            Some("digest:p_66666666:k1")
        );
        assert_eq!(
            vault.read("p_66666667").unwrap()[1].as_deref(),
            Some("digest:p_66666667:k2")
        );
    }

    #[test]
    fn proxy_password_is_internal_only_and_oauth_stays_rejected() {
        assert_eq!(ALLOWED_SECRET_KEYS.len(), 10);
        for key in [
            PROXY_PASSWORD_KEY,
            PROXY_HTTP_PASSWORD_KEY,
            PROXY_HTTPS_PASSWORD_KEY,
            PROXY_SOCKS5_PASSWORD_KEY,
        ] {
            assert!(validate_secret_key(key).is_ok());
            assert!(validate_public_secret_key(key).is_err());
            assert!(is_shared_secret_key(key));
        }
        assert!(validate_public_secret_key("llm_api_key").is_ok());
        assert!(validate_public_secret_key("llm_oauth_p_ab12cd34").is_err());
    }

    /// 形状规则 `^[a-z0-9_]{1,64}$`:空串、大写、连字符、空格、
    /// 超长(65 字符)全部拒绝 —— 即便它们不指向任何真实条目。
    #[test]
    fn validate_secret_key_rejects_invalid_shapes() {
        assert!(validate_secret_key("").is_err());
        assert!(validate_secret_key("LLM_API_KEY").is_err());
        assert!(validate_secret_key("llm-api-key").is_err());
        assert!(validate_secret_key("llm api key").is_err());
        assert!(validate_secret_key(&"a".repeat(65)).is_err());
        // 非 ASCII(多字节)也拒绝 —— chars() 逐字符判定,不会 panic。
        assert!(validate_secret_key("密钥").is_err());
    }

    /// 形状合法但不在白名单的键必须拒绝 —— 这是防前端把本命令当通用
    /// keychain 原语用的关键一环(比如 auth 的 refresh_token 形状合法,
    /// 但绝不允许经此命令读取)。
    #[test]
    fn validate_secret_key_rejects_non_whitelisted_keys() {
        assert!(validate_secret_key("refresh_token").is_err());
        assert!(validate_secret_key("access_token").is_err());
        assert!(validate_secret_key("search_api_key_bing").is_err());
        assert!(validate_secret_key("a".repeat(64).as_str()).is_err());
    }

    /// blob 解析(2026-08-25 合并条目):白名单 key 保留;非白名单字段
    /// (refresh_token / 手工塞入 / 已退役 key)静默丢弃;坏 JSON 报错
    /// —— get 路径不得静默丢 secret。
    #[test]
    fn parse_blob_filters_to_whitelist_and_rejects_corrupt() {
        let raw = r#"{"llm_api_key":"sk-1","refresh_token":"x","unknown_key":"y"}"#;
        let map = parse_blob(raw).unwrap();
        assert_eq!(map.get("llm_api_key").map(String::as_str), Some("sk-1"));
        assert!(!map.contains_key("refresh_token"));
        assert!(!map.contains_key("unknown_key"));
        assert!(parse_blob("not json").is_err());
        assert!(parse_blob("").is_err());
        // 非 string 值(手工编辑塞入)整体解析失败,不部分收留。
        assert!(parse_blob(r#"{"llm_api_key":1}"#).is_err());
    }

    /// 2026-08-29 模型一级公民(spec 2026-08-28-model-profiles-design):
    /// per-profile BYOK key 走 `llm_api_key_<profileId>` 前缀放行;
    /// 空后缀与形状非法仍拒。
    #[test]
    fn validate_secret_key_accepts_llm_api_key_prefix() {
        assert!(validate_secret_key("llm_api_key_m_ab12cd34").is_ok());
        assert!(validate_secret_key("llm_api_key_m_1").is_ok());
        // 空前缀 body(裸 "llm_api_key_")拒绝 —— 不是合法 profile key。
        assert!(validate_secret_key("llm_api_key_").is_err());
        // 旧单 key 仍精确放行(回滚兜底,下版本退役)。
        assert!(validate_secret_key("llm_api_key").is_ok());
        // 大写/连字符仍被形状规则拒(与前缀放行无关)。
        assert!(validate_secret_key("llm_api_key_M_AB").is_err());
        assert!(validate_secret_key("llm_api_key_m-ab").is_err());
    }

    /// blob 解析保留 per-profile 前缀 key(否则写入后读回即丢)。
    #[test]
    fn parse_blob_keeps_llm_api_key_prefix_keys() {
        let raw = r#"{"llm_api_key_m_ab12cd34":"sk-1","refresh_token":"x"}"#;
        let map = parse_blob(raw).unwrap();
        assert_eq!(
            map.get("llm_api_key_m_ab12cd34").map(String::as_str),
            Some("sk-1")
        );
        assert!(!map.contains_key("refresh_token"));
    }

    #[test]
    fn blob_serialize_parse_roundtrip() {
        let mut map = HashMap::new();
        map.insert("llm_api_key".to_string(), "sk-abc".to_string());
        map.insert("channel_wecom_secret".to_string(), "wsec".to_string());
        let parsed = parse_blob(&serialize_blob(&map)).unwrap();
        assert_eq!(parsed, map);
    }

    /// 合并条目 account 不得进入白名单 —— 否则前端
    /// secret_get("secrets") 能绕开逐键把关整份读走 blob。
    #[test]
    fn blob_account_not_whitelisted() {
        assert!(!ALLOWED_SECRET_KEYS.contains(&SECRETS_BLOB_ACCOUNT));
        assert!(validate_secret_key(SECRETS_BLOB_ACCOUNT).is_err());
    }

    /// key → service 路由(2026-10-07):仅 per-entry BYOK key 走共享命名
    /// 空间;裸 llm_api_key 与 search / channel 白名单 key 维持 variant 隔离。
    #[test]
    fn service_for_key_routes_shared_credentials_and_keeps_rest_per_variant() {
        for region in [Region::Cn, Region::Intl] {
            for staging in [true, false] {
                let variant = keychain_service(region, staging);
                assert_eq!(
                    service_for_key("llm_api_key_m_ab12cd34", region, staging),
                    "com.kaya.byok"
                );
                assert_eq!(
                    service_for_key("llm_api_key_m_1", region, staging),
                    "com.kaya.byok"
                );
                // 裸 llm_api_key(旧单 key 形态)与其余白名单 key 不动。
                assert_eq!(service_for_key("llm_api_key", region, staging), variant);
                assert_eq!(
                    service_for_key("search_api_key_tavily", region, staging),
                    variant
                );
                assert_eq!(
                    service_for_key("channel_feishu_app_secret", region, staging),
                    variant
                );
                assert_eq!(
                    service_for_key("channel_slack_bot_token", region, staging),
                    variant
                );
            }
        }
    }

    #[test]
    fn proxy_password_is_shared_across_variants_in_both_layouts() {
        let _g = blob_lock();
        let be = FakeSecretsBackend::new();
        let mut vault = HashMap::new();
        vault.insert(
            PROXY_PASSWORD_KEY.to_string(),
            "shared-proxy-secret".to_string(),
        );
        vault.insert(
            "authv:cn:search_api_key_tavily".to_string(),
            "cn-only-search-key".to_string(),
        );
        be.insert(
            byok_keychain_service(),
            VAULT_ACCOUNT,
            &serialize_blob(&vault),
        );

        for region in [Region::Cn, Region::Intl] {
            for staging in [false, true] {
                let tag = crate::auth_region::keychain_variant_tag(region, staging);
                reset_unified_migration_clear_for_test(tag);
                assert_eq!(
                    service_for_key(PROXY_PASSWORD_KEY, region, staging),
                    byok_keychain_service(),
                    "Windows Legacy proxy password 必须跨 variant 共享"
                );
                assert_eq!(
                    vault_storage_key(region, staging, PROXY_PASSWORD_KEY),
                    PROXY_PASSWORD_KEY
                );
                assert_eq!(
                    secret_get_with(
                        &be,
                        BlobLayout::Unified,
                        region,
                        staging,
                        PROXY_PASSWORD_KEY,
                    )
                    .unwrap()
                    .as_deref(),
                    Some("shared-proxy-secret")
                );
                let expected_search = if region == Region::Cn && !staging {
                    Some("cn-only-search-key")
                } else {
                    None
                };
                assert_eq!(
                    secret_get_with(
                        &be,
                        BlobLayout::Unified,
                        region,
                        staging,
                        "search_api_key_tavily",
                    )
                    .unwrap()
                    .as_deref(),
                    expected_search,
                    "其他 secret 不得跨 variant 串号"
                );
            }
        }
    }

    fn reset_all_variant_migration_state() {
        for tag in VARIANT_TAGS {
            reset_unified_migration_clear_for_test(tag);
        }
    }

    fn write_fake_vault(be: &FakeSecretsBackend, map: &HashMap<String, String>) {
        be.insert(byok_keychain_service(), VAULT_ACCOUNT, &serialize_blob(map));
    }

    fn read_fake_vault(be: &FakeSecretsBackend) -> HashMap<String, String> {
        be.get(byok_keychain_service(), VAULT_ACCOUNT)
            .unwrap()
            .map(|raw| parse_vault(&raw).unwrap())
            .unwrap_or_default()
    }

    #[test]
    fn unified_proxy_password_migrates_from_every_old_variant_across_variants() {
        let _g = blob_lock();
        for source_tag in VARIANT_TAGS {
            reset_all_variant_migration_state();
            let be = FakeSecretsBackend::new();
            let old_key = format!("{VARIANT_KEY_PREFIX}{source_tag}:{PROXY_PASSWORD_KEY}");
            let value = format!("old-{source_tag}-proxy-secret");
            write_fake_vault(&be, &HashMap::from([(old_key, value.clone())]));

            let loaded = secret_get_with(
                &be,
                BlobLayout::Unified,
                Region::Intl,
                true,
                PROXY_PASSWORD_KEY,
            )
            .unwrap();

            assert_eq!(loaded.as_deref(), Some(value.as_str()));
            let stored = read_fake_vault(&be);
            assert_eq!(stored.get(PROXY_PASSWORD_KEY), Some(&value));
            for tag in VARIANT_TAGS {
                assert!(
                    !stored
                        .contains_key(&format!("{VARIANT_KEY_PREFIX}{tag}:{PROXY_PASSWORD_KEY}")),
                    "迁移后必须清理 {tag} 旧副本"
                );
            }
        }
    }

    #[test]
    fn unified_proxy_password_migration_write_failure_returns_loaded_value() {
        let _g = blob_lock();
        reset_all_variant_migration_state();
        let be = FakeSecretsBackend::new();
        let old_key = format!("{VARIANT_KEY_PREFIX}cn_dev:{PROXY_PASSWORD_KEY}");
        write_fake_vault(
            &be,
            &HashMap::from([(old_key.clone(), "retained-proxy-secret".into())]),
        );
        be.fail_next_set();

        let loaded = secret_get_with(
            &be,
            BlobLayout::Unified,
            Region::Intl,
            false,
            PROXY_PASSWORD_KEY,
        )
        .unwrap();

        assert_eq!(loaded.as_deref(), Some("retained-proxy-secret"));
        let stored = read_fake_vault(&be);
        assert!(!stored.contains_key(PROXY_PASSWORD_KEY));
        assert!(stored.contains_key(&old_key));
        *be.fail_set_from.lock().unwrap() = None;
        reset_all_variant_migration_state();
        assert_eq!(
            secret_get_with(
                &be,
                BlobLayout::Unified,
                Region::Cn,
                false,
                PROXY_PASSWORD_KEY,
            )
            .unwrap()
            .as_deref(),
            Some("retained-proxy-secret")
        );
        assert_eq!(
            read_fake_vault(&be)
                .get(PROXY_PASSWORD_KEY)
                .map(String::as_str),
            Some("retained-proxy-secret")
        );
    }

    #[test]
    fn unified_proxy_password_migration_retries_without_dropping_concurrent_writes() {
        let _g = blob_lock();
        reset_all_variant_migration_state();
        let be = FakeSecretsBackend::new();
        let old_key = format!("{VARIANT_KEY_PREFIX}cn_dev:{PROXY_PASSWORD_KEY}");
        let concurrent_key = format!("{VARIANT_KEY_PREFIX}intl:refresh_token");
        write_fake_vault(
            &be,
            &HashMap::from([(old_key.clone(), "old-proxy-secret".to_string())]),
        );
        // 迁移首次写落地后,对端整 item 写入自己的 refresh token(同时基于
        // 最新读保留了迁移源)。迁移必须 read-back 发现被覆盖后重试,且不得
        // 丢掉对端 key。
        let clobber = HashMap::from([
            (old_key.clone(), "old-proxy-secret".to_string()),
            (concurrent_key.clone(), "concurrent-rt".to_string()),
        ]);
        be.clobber_vault_after_set(&serialize_blob(&clobber), 1);

        let loaded = secret_get_with(
            &be,
            BlobLayout::Unified,
            Region::Intl,
            true,
            PROXY_PASSWORD_KEY,
        )
        .unwrap();

        assert_eq!(loaded.as_deref(), Some("old-proxy-secret"));
        let stored = read_fake_vault(&be);
        assert_eq!(
            stored.get(PROXY_PASSWORD_KEY).map(String::as_str),
            Some("old-proxy-secret")
        );
        assert_eq!(
            stored.get(&concurrent_key).map(String::as_str),
            Some("concurrent-rt"),
            "并发写入的 refresh token 不得被迁移覆盖"
        );
        assert!(!stored.contains_key(&old_key));
    }

    #[test]
    fn all_variant_services_follows_variant_tag_order() {
        let pairs = [
            (Region::Cn, false),
            (Region::Cn, true),
            (Region::Intl, false),
            (Region::Intl, true),
        ];
        for ((region, staging), (tag, service)) in pairs
            .iter()
            .zip(VARIANT_TAGS.iter().zip(all_variant_services()))
        {
            assert_eq!(
                crate::auth_region::keychain_variant_tag(*region, *staging),
                *tag
            );
            assert_eq!(keychain_service(*region, *staging), service);
        }
    }

    #[test]
    fn unified_proxy_password_set_cleans_every_old_variant() {
        let _g = blob_lock();
        reset_all_variant_migration_state();
        let be = FakeSecretsBackend::new();
        let mut vault = HashMap::new();
        for tag in VARIANT_TAGS {
            vault.insert(
                format!("{VARIANT_KEY_PREFIX}{tag}:{PROXY_PASSWORD_KEY}"),
                format!("stale-{tag}"),
            );
        }
        write_fake_vault(&be, &vault);

        secret_set_with(
            &be,
            BlobLayout::Unified,
            Region::Cn,
            false,
            PROXY_PASSWORD_KEY,
            "new-shared-proxy-secret",
        )
        .unwrap();

        let stored = read_fake_vault(&be);
        assert_eq!(
            stored.get(PROXY_PASSWORD_KEY).map(String::as_str),
            Some("new-shared-proxy-secret")
        );
        for tag in VARIANT_TAGS {
            assert!(
                !stored.contains_key(&format!("{VARIANT_KEY_PREFIX}{tag}:{PROXY_PASSWORD_KEY}"))
            );
        }
    }

    #[test]
    fn unified_proxy_password_delete_cleans_every_variant_without_resurrection() {
        let _g = blob_lock();
        reset_all_variant_migration_state();
        let be = FakeSecretsBackend::new();
        let mut vault = HashMap::from([(
            PROXY_PASSWORD_KEY.to_string(),
            "shared-proxy-secret".to_string(),
        )]);
        for tag in VARIANT_TAGS {
            vault.insert(
                format!("{VARIANT_KEY_PREFIX}{tag}:{PROXY_PASSWORD_KEY}"),
                format!("stale-{tag}"),
            );
        }
        write_fake_vault(&be, &vault);

        secret_delete_with(
            &be,
            BlobLayout::Unified,
            Region::Cn,
            false,
            PROXY_PASSWORD_KEY,
        )
        .unwrap();

        let stored = read_fake_vault(&be);
        assert!(!stored.contains_key(PROXY_PASSWORD_KEY));
        for tag in VARIANT_TAGS {
            assert!(
                !stored.contains_key(&format!("{VARIANT_KEY_PREFIX}{tag}:{PROXY_PASSWORD_KEY}"))
            );
        }
        reset_all_variant_migration_state();
        assert_eq!(
            secret_get_with(
                &be,
                BlobLayout::Unified,
                Region::Intl,
                true,
                PROXY_PASSWORD_KEY,
            )
            .unwrap(),
            None
        );
    }

    /// profile key 读决策(2026-10-07):共享优先;共享未命中回退 variant
    /// 并标记迁移;双空 = None。
    #[test]
    fn profile_read_decision_prefers_shared_and_marks_migration() {
        // 共享命中:直接用,不迁移(即使 variant 有残值也以共享为权威)。
        assert_eq!(
            profile_read_decision(Some("sk-shared".into()), Some("sk-variant".into())),
            (Some("sk-shared".into()), false)
        );
        assert_eq!(
            profile_read_decision(Some("sk-shared".into()), None),
            (Some("sk-shared".into()), false)
        );
        // 共享未命中、variant 命中:回退取值 + 惰性迁移。
        assert_eq!(
            profile_read_decision(None, Some("sk-variant".into())),
            (Some("sk-variant".into()), true)
        );
        // 双侧都没有 = 未配置。
        assert_eq!(profile_read_decision(None, None), (None, false));
    }

    // keychain 读写本身(含双命名空间迁移的 I/O 编排)不单测:与
    // auth_tauri.rs 一致,macOS keychain 在 CI/headless 环境不可用,auth 的
    // store_tokens/load_refresh_token 同样只经纯函数间接覆盖。可测的决策
    // (service 路由 / 回退与迁移判定)已抽成上方纯函数。
    //
    // Phase 3 Task 1 补充:OAuth token 存储的**分代编排**(Windows
    // manifest + chunk + SHA-256)经 `OAuthKeychain` 抽象 + 内存 fake
    // 全量覆盖 —— 真实 keyring 粘合层(KeyringOAuthKeychain)仍与既有
    // 口径一致不单测。

    // ─── Phase 3 Task 1:供应商 OAuth token 独立存储 ─────────────────────

    fn test_bundle() -> OAuthTokenBundle {
        OAuthTokenBundle {
            access_token: "access-token-1".to_string(),
            refresh_token: "refresh-token-1".to_string(),
            expires_at: 1_800_000_000,
            device_id: "11111111-2222-3333-4444-555555555555".to_string(),
            account_id: None,
        }
    }

    /// 通用 IPC 绝不读写 OAuth token 域:形状合法的 `llm_oauth_*` 也拒
    /// (fail-closed;token 只经内部 API 存取)。
    #[test]
    fn validate_secret_key_rejects_llm_oauth_keys() {
        assert!(validate_secret_key("llm_oauth_p_ab12cd34").is_err());
        assert!(validate_secret_key("llm_oauth_kimi").is_err());
        assert!(validate_secret_key("llm_oauth_").is_err());
    }

    /// 手工塞进通用 blob 的 llm_oauth_* 字段在解析时被丢弃(兜底防御,
    /// 与 refresh_token 同口径 —— 就算有人手改 Keychain 也不会被通用
    /// 读路径带出来)。
    #[test]
    fn parse_blob_drops_llm_oauth_keys() {
        let raw = r#"{"llm_api_key":"sk-1","llm_oauth_p_ab12cd34":"{\"access_token\":\"x\"}"}"#;
        let map = parse_blob(raw).unwrap();
        assert!(!map.contains_key("llm_oauth_p_ab12cd34"));
        assert_eq!(map.get("llm_api_key").map(String::as_str), Some("sk-1"));
    }

    /// provider_id 形状闸 + 逻辑键 account 形态(`llm_oauth_<provider_id>`)。
    #[test]
    fn oauth_provider_id_and_account_shape() {
        assert!(validate_oauth_provider_id("p_ab12cd34").is_ok());
        assert!(validate_oauth_provider_id("deepseek").is_ok()); // legacy id 形态
        assert!(validate_oauth_provider_id("").is_err());
        assert!(validate_oauth_provider_id("P_AB").is_err());
        assert!(validate_oauth_provider_id("p-ab").is_err());
        assert!(validate_oauth_provider_id("p ab").is_err());
        assert!(validate_oauth_provider_id(&"a".repeat(65)).is_err());
        assert_eq!(oauth_account("p_ab12cd34"), "llm_oauth_p_ab12cd34");
    }

    /// 内部 API 入口先校验 provider_id(零 keychain 访问):非法 id 三个
    /// 入口全部 fail-closed。合法 id 的存储路径由下方 `*_with` + fake
    /// keychain 覆盖(CI / headless 无真实 keychain)。
    #[test]
    fn oauth_sync_entry_points_validate_before_keychain() {
        let bundle = test_bundle();
        assert!(oauth_token_get_sync(Region::Cn, false, "BAD").is_err());
        assert!(oauth_token_delete_sync(Region::Cn, false, "BAD").is_err());
        assert!(oauth_token_set_sync(Region::Cn, false, "BAD", &bundle).is_err());
    }

    /// 分片纯函数:按 UTF-16 单元预算切,不劈开字符边界,round-trip 无损。
    #[test]
    fn oauth_partition_splits_by_utf16_budget_and_round_trips() {
        let ascii = "a".repeat(2500);
        let chunks = partition_oauth_chunks(&ascii, OAUTH_CHUNK_BUDGET_CHARS);
        assert_eq!(chunks.len(), 3);
        for c in &chunks {
            assert!(c.encode_utf16().count() <= OAUTH_CHUNK_BUDGET_CHARS);
        }
        assert_eq!(chunks.concat(), ascii);
        // 非 BMP 字符(代理对 = 2 UTF-16 单元)按单元计量,且不劈开字符
        // 边界(折行重绘场景的同款口径)。
        let wide = "😀".repeat(1200); // 2400 单元 → 3 片
        let chunks = partition_oauth_chunks(&wide, OAUTH_CHUNK_BUDGET_CHARS);
        assert_eq!(chunks.len(), 3);
        for c in &chunks {
            assert!(c.encode_utf16().count() <= OAUTH_CHUNK_BUDGET_CHARS);
            assert!(c.chars().all(|ch| ch == '😀'));
        }
        assert_eq!(chunks.concat(), wide);
        // 空串 → 单片空。
        assert_eq!(
            partition_oauth_chunks("", OAUTH_CHUNK_BUDGET_CHARS),
            vec![String::new()]
        );
    }

    /// manifest 纯函数:代号 + 分片数 + 每片 SHA-256;解析 / 装配
    /// round-trip;装配结果 = 分片原文拼接。
    #[test]
    fn oauth_manifest_round_trips_with_per_chunk_hashes() {
        let chunks = vec!["hello ".to_string(), "world".to_string()];
        let raw = build_oauth_manifest(7, &chunks);
        let m = parse_oauth_manifest(&raw).unwrap();
        assert_eq!(m.gen, 7);
        assert_eq!(m.chunk_count, 2);
        assert_eq!(m.sha256, vec![sha256_hex("hello "), sha256_hex("world")]);
        let slots: Vec<Option<String>> = chunks.iter().cloned().map(Some).collect();
        assert_eq!(
            assemble_oauth_generation(&m, &slots).unwrap(),
            "hello world"
        );
    }

    /// manifest 形状闸:坏 JSON / gen=0 / 分片数 0 或超上界 / 哈希清单与
    /// 分片数不一致,全部 fail-closed。
    #[test]
    fn oauth_manifest_rejects_corrupt_and_inconsistent() {
        assert!(parse_oauth_manifest("not json").is_err());
        assert!(parse_oauth_manifest("{}").is_err());
        assert!(parse_oauth_manifest(
            &serde_json::json!({"gen": 0, "chunk_count": 1, "sha256": ["x"]}).to_string()
        )
        .is_err());
        assert!(parse_oauth_manifest(
            &serde_json::json!({"gen": 1, "chunk_count": 0, "sha256": []}).to_string()
        )
        .is_err());
        assert!(parse_oauth_manifest(
            &serde_json::json!({"gen": 1, "chunk_count": MAX_OAUTH_CHUNKS + 1, "sha256": []})
                .to_string()
        )
        .is_err());
        assert!(parse_oauth_manifest(
            &serde_json::json!({"gen": 1, "chunk_count": 2, "sha256": ["x"]}).to_string()
        )
        .is_err());
    }

    /// 装配闸:分片缺失 / 内容被篡改(哈希不匹配)→ Err(fail-closed,
    /// 绝不部分拼接)。
    #[test]
    fn oauth_generation_assembly_fails_closed_on_missing_or_mismatched_chunks() {
        let chunks = vec!["aa".to_string(), "bb".to_string()];
        let m = parse_oauth_manifest(&build_oauth_manifest(1, &chunks)).unwrap();
        assert!(assemble_oauth_generation(&m, &[Some("aa".into()), None]).is_err());
        assert!(assemble_oauth_generation(&m, &[Some("aa".into()), Some("XX".into())]).is_err());
        assert_eq!(
            assemble_oauth_generation(&m, &[Some("aa".into()), Some("bb".into())]).unwrap(),
            "aabb"
        );
    }

    /// 内存 fake keychain:可注入「从第 N 次 set 起全部失败」模拟写入
    /// 中断(Windows 分代编排必须在 macOS host 上可测;真实 keyring 在
    /// CI / headless 不可用,见 tests 模块尾注)。
    #[derive(Default)]
    struct FakeOAuthKeychain {
        map: std::cell::RefCell<HashMap<String, String>>,
        set_calls: std::cell::Cell<usize>,
        fail_set_from: std::cell::Cell<Option<usize>>,
    }

    impl FakeOAuthKeychain {
        fn new() -> Self {
            Self::default()
        }

        /// 下一次 set 起全部失败。
        fn fail_next_set(&self) {
            self.fail_set_from.set(Some(self.set_calls.get()));
        }

        /// 再下一次 set 起失败(让紧邻的 1 个 set 成功、之后失败)。
        fn fail_set_after_next(&self) {
            self.fail_set_from.set(Some(self.set_calls.get() + 1));
        }

        fn accounts(&self) -> Vec<String> {
            let mut keys: Vec<String> = self.map.borrow().keys().cloned().collect();
            keys.sort();
            keys
        }
    }

    impl OAuthKeychain for FakeOAuthKeychain {
        fn get(&self, account: &str) -> Result<Option<String>, String> {
            Ok(self.map.borrow().get(account).cloned())
        }

        fn set(&self, account: &str, value: &str) -> Result<(), String> {
            let n = self.set_calls.get();
            self.set_calls.set(n + 1);
            if self.fail_set_from.get().is_some_and(|from| n >= from) {
                return Err(format!("fake keychain set {account}: injected failure"));
            }
            self.map
                .borrow_mut()
                .insert(account.to_string(), value.to_string());
            Ok(())
        }

        fn delete(&self, account: &str) -> Result<(), String> {
            self.map.borrow_mut().remove(account);
            Ok(())
        }
    }

    /// 内存 fake(2026-10-21,vault 编排测试):与 FakeOAuthKeychain 同型,
    /// 键 = (service, account);Mutex 版(FakeOAuthKeychain 的 RefCell 不
    /// 满足 VaultOAuthKeychain 的 Send + Sync 要求)。
    struct FakeSecretsBackend {
        lock_root: Option<std::path::PathBuf>,
        lock_attempt: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        delete_calls: std::sync::atomic::AtomicUsize,
        map: Mutex<HashMap<(String, String), String>>,
        set_calls: std::sync::atomic::AtomicUsize,
        /// get 调用计数(2026-10-22 五轮 review Minor 3):净空标记的性能
        /// 契约是置位后零后端**读**,探测全是 get,只数 set 测不出回归。
        get_calls: std::sync::atomic::AtomicUsize,
        fail_set_from: Mutex<Option<usize>>,
        /// 按 account 注入 get 失败(模拟 ACL 拒绝;2026-10-22 review 回归
        /// 测试用 —— 需要「其余源读成功、单个 per-key 读 Err」的组合,故按
        /// account 粒度而非 fail_set_from 的全局计数粒度)。
        fail_get_accounts: Mutex<HashSet<String>>,
        /// 按 (service, account) 注入 get 失败(2026-10-22 终审 Important
        /// 1 回归:variant / shared blob 同名 account `secrets`,需要只挂
        /// 其中一个源)。
        fail_get_scoped: Mutex<HashSet<(String, String)>>,
        /// 按 account 注入 delete 失败(2026-10-22 终审 Important 2 回归:
        /// 模拟迁移 / 删除路径的 ACL 删拒绝)。
        fail_delete_accounts: Mutex<HashSet<String>>,
        /// 跨进程并发写模拟(2026-10-22 master 复审 B1 回归):对 vault 的
        /// 每次成功 set/delete 之后,立即把 vault 内容覆写为 payload ——
        /// 等价对端进程的整 item 写落在「我们的 write/delete → read-back」
        /// 之间。remaining 归零停用;usize::MAX = 每次都覆写(测重试耗尽)。
        clobber_vault: Mutex<Option<(String, usize)>>,
    }

    impl FakeSecretsBackend {
        fn new() -> Self {
            Self {
                lock_root: None,
                lock_attempt: Mutex::new(None),
                delete_calls: std::sync::atomic::AtomicUsize::new(0),
                map: Mutex::new(HashMap::new()),
                set_calls: std::sync::atomic::AtomicUsize::new(0),
                get_calls: std::sync::atomic::AtomicUsize::new(0),
                fail_set_from: Mutex::new(None),
                fail_get_accounts: Mutex::new(HashSet::new()),
                fail_get_scoped: Mutex::new(HashSet::new()),
                fail_delete_accounts: Mutex::new(HashSet::new()),
                clobber_vault: Mutex::new(None),
            }
        }

        /// 之后 times 次对 vault 的成功 set/delete 之后,立即把 vault
        /// 覆写为 payload(模拟对端进程并发整 item 写)。
        fn clobber_vault_after_set(&self, payload: &str, times: usize) {
            *self.clobber_vault.lock().unwrap() = Some((payload.to_string(), times));
        }

        /// set / delete 命中 vault 条目后调用:按 clobber_vault 配置覆写
        /// (对端写落在「我们的 write/delete → read-back」之间)。
        fn maybe_clobber_vault(&self, service: &str, account: &str) {
            if service != byok_keychain_service() || account != VAULT_ACCOUNT {
                return;
            }
            let mut clobber = self.clobber_vault.lock().unwrap();
            let Some((payload, remaining)) = clobber.as_mut() else {
                return;
            };
            if *remaining == 0 {
                return;
            }
            *remaining -= 1;
            let payload = payload.clone();
            drop(clobber);
            self.map
                .lock()
                .unwrap()
                .insert((service.to_string(), account.to_string()), payload);
        }

        fn insert(&self, service: &str, account: &str, value: &str) {
            self.map.lock().unwrap().insert(
                (service.to_string(), account.to_string()),
                value.to_string(),
            );
        }

        fn has(&self, service: &str, account: &str) -> bool {
            self.map
                .lock()
                .unwrap()
                .contains_key(&(service.to_string(), account.to_string()))
        }

        /// 下一次 set 起全部失败(模拟迁移写中断)。
        fn fail_next_set(&self) {
            *self.fail_set_from.lock().unwrap() = Some(self.set_calls.load(Ordering::Relaxed));
        }

        /// 指定 account 的 get 起失败(模拟 keychain 读拒绝)。
        fn fail_get(&self, account: &str) {
            self.fail_get_accounts
                .lock()
                .unwrap()
                .insert(account.to_string());
        }

        fn unfail_get(&self, account: &str) {
            self.fail_get_accounts.lock().unwrap().remove(account);
        }

        /// 指定 (service, account) 的 get 起失败。
        fn fail_get_scoped(&self, service: &str, account: &str) {
            self.fail_get_scoped
                .lock()
                .unwrap()
                .insert((service.to_string(), account.to_string()));
        }

        fn unfail_get_scoped(&self, service: &str, account: &str) {
            self.fail_get_scoped
                .lock()
                .unwrap()
                .remove(&(service.to_string(), account.to_string()));
        }

        /// 指定 account 的 delete 起失败。
        fn fail_delete(&self, account: &str) {
            self.fail_delete_accounts
                .lock()
                .unwrap()
                .insert(account.to_string());
        }

        fn unfail_delete(&self, account: &str) {
            self.fail_delete_accounts.lock().unwrap().remove(account);
        }
    }

    impl SecretsBackend for FakeSecretsBackend {
        fn vault_lock_root(&self) -> Result<Option<std::path::PathBuf>, String> {
            if let Some(signal) = self.lock_attempt.lock().unwrap().take() {
                let _ = signal.send(());
            }
            Ok(self.lock_root.clone())
        }
        fn get(&self, service: &str, account: &str) -> Result<Option<String>, String> {
            self.get_calls.fetch_add(1, Ordering::Relaxed);
            if self.fail_get_accounts.lock().unwrap().contains(account)
                || self
                    .fail_get_scoped
                    .lock()
                    .unwrap()
                    .contains(&(service.to_string(), account.to_string()))
            {
                return Err(format!("fake keychain get {account}: injected failure"));
            }
            Ok(self
                .map
                .lock()
                .unwrap()
                .get(&(service.to_string(), account.to_string()))
                .cloned())
        }

        fn set(&self, service: &str, account: &str, value: &str) -> Result<(), String> {
            if let Some(root) = &self.lock_root {
                assert_eq!(
                    acquire_vault_file_lock(
                        root,
                        &vault_lock_identity(),
                        std::time::Duration::ZERO
                    )
                    .unwrap_err(),
                    "keychain_vault_lock_timeout",
                    "set必须仍持namespace事务锁"
                );
            }
            let n = self.set_calls.fetch_add(1, Ordering::Relaxed);
            if self
                .fail_set_from
                .lock()
                .unwrap()
                .is_some_and(|from| n >= from)
            {
                return Err(format!("fake keychain set {account}: injected failure"));
            }
            self.map.lock().unwrap().insert(
                (service.to_string(), account.to_string()),
                value.to_string(),
            );
            self.maybe_clobber_vault(service, account);
            Ok(())
        }

        fn delete(&self, service: &str, account: &str) -> Result<(), String> {
            if let Some(root) = &self.lock_root {
                assert_eq!(
                    acquire_vault_file_lock(
                        root,
                        &vault_lock_identity(),
                        std::time::Duration::ZERO
                    )
                    .unwrap_err(),
                    "keychain_vault_lock_timeout",
                    "legacy清理必须仍持namespace事务锁"
                );
            }
            self.delete_calls.fetch_add(1, Ordering::Relaxed);
            if self.fail_delete_accounts.lock().unwrap().contains(account) {
                return Err(format!("fake keychain delete {account}: injected failure"));
            }
            self.map
                .lock()
                .unwrap()
                .remove(&(service.to_string(), account.to_string()));
            self.maybe_clobber_vault(service, account);
            Ok(())
        }
    }

    /// 统一迁移:三个旧域(variant blob / variant refresh_token / 共享 BYOK
    /// blob)折叠进 vault,旧条目删除;variant blob 的裸键归 `authv:<tag>:`,
    /// BYOK 键保持全局族;2026-08-25 前的 per-key 遗留一并迁入。
    #[test]
    fn unified_migration_folds_all_legacy_domains_and_deletes_them() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Cn, false);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        let variant = keychain_service(Region::Cn, false); // com.kaya.auth
        let shared = byok_keychain_service(); // com.kaya.byok
        be.insert(variant, "secrets", r#"{"search_api_key_tavily":"tv-1"}"#);
        be.insert(variant, "refresh_token", "rt-1");
        be.insert(variant, "access_token", "at-legacy");
        be.insert(variant, "channel_wecom_secret", "wsec-1"); // per-key 遗留
        be.insert(
            shared,
            "secrets",
            r#"{"llm_api_key_p_ab12cd34":"sk-1","channel_slack_bot_token":"xoxb-1"}"#,
        );

        ensure_unified_migration_with(&be, Region::Cn, false).unwrap();

        let vault_raw = be.get(shared, "vault").unwrap().expect("vault must exist");
        let vault = parse_vault(&vault_raw).unwrap();
        assert_eq!(
            vault
                .get("authv:cn:search_api_key_tavily")
                .map(String::as_str),
            Some("tv-1")
        );
        assert_eq!(
            vault.get("authv:cn:refresh_token").map(String::as_str),
            Some("rt-1")
        );
        assert_eq!(
            vault
                .get("authv:cn:channel_wecom_secret")
                .map(String::as_str),
            Some("wsec-1")
        );
        assert_eq!(
            vault.get("llm_api_key_p_ab12cd34").map(String::as_str),
            Some("sk-1")
        );
        // 2026-10-22 终审 M-1:shared blob 混入的裸白名单键(构造上不可能,
        // 防御纵深)经 vault_storage_key 归 variant 域,而非裸键 verbatim
        // 写进 vault 被 parse_vault 滤掉(静默丢失)。
        assert_eq!(
            vault
                .get("authv:cn:channel_slack_bot_token")
                .map(String::as_str),
            Some("xoxb-1")
        );
        // 旧条目全删(含只删不读的 access_token)。
        for account in [
            "secrets",
            "refresh_token",
            "access_token",
            "channel_wecom_secret",
        ] {
            assert!(
                !be.has(variant, account),
                "legacy {account} must be deleted"
            );
        }
        assert!(!be.has(shared, "secrets"));
        // access_token 不进 vault(2026-08-04 起无读点)。
        assert!(!vault.contains_key("authv:cn:access_token"));
    }

    /// vault 已有权威值不被旧值覆盖(同 load_blob_migrating 语义),旧条目
    /// 仍被删除。
    #[test]
    fn unified_migration_keeps_vault_authoritative_values() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Cn, true);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        let variant = keychain_service(Region::Cn, true);
        let shared = byok_keychain_service();
        be.insert(
            shared,
            "vault",
            r#"{"authv:cn_dev:refresh_token":"rt-new"}"#,
        );
        be.insert(variant, "refresh_token", "rt-stale");

        ensure_unified_migration_with(&be, Region::Cn, true).unwrap();

        let vault = parse_vault(&be.get(shared, "vault").unwrap().unwrap()).unwrap();
        assert_eq!(
            vault.get("authv:cn_dev:refresh_token").map(String::as_str),
            Some("rt-new")
        );
        assert!(!be.has(variant, "refresh_token"));
    }

    /// 迁移写失败:已读到的值不丢(旧条目原样保留),不置净空标记,下次
    /// 访问重试并完成。
    #[test]
    fn unified_migration_write_failure_retries_next_access() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Intl, false);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        let variant = keychain_service(Region::Intl, false);
        let shared = byok_keychain_service();
        be.insert(variant, "refresh_token", "rt-1");

        be.fail_next_set();
        assert!(ensure_unified_migration_with(&be, Region::Intl, false).is_err());
        assert!(be.has(variant, "refresh_token"), "写失败不得删旧条目");
        assert!(!be.has(shared, "vault"));

        // 重试(不再注入失败):完成迁移并删除旧条目。
        *be.fail_set_from.lock().unwrap() = None;
        ensure_unified_migration_with(&be, Region::Intl, false).unwrap();
        let vault = parse_vault(&be.get(shared, "vault").unwrap().unwrap()).unwrap();
        assert_eq!(
            vault.get("authv:intl:refresh_token").map(String::as_str),
            Some("rt-1")
        );
        assert!(!be.has(variant, "refresh_token"));
    }

    /// 回归(2026-10-22 master 复审 B1):迁移折叠写与对端进程的整 item
    /// 写竞争 —— 对端(dev variant)的陈旧整 item 写落在我们 write →
    /// read-back 之间,把刚折叠的 cn 字段整体覆盖;read-back 校验发现
    /// 折叠键缺失,基于对端最新写重放后双方字段并存,旧条目照常删除。
    #[test]
    fn unified_migration_fold_survives_concurrent_clobber() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Cn, false);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        let variant = keychain_service(Region::Cn, false);
        let shared = byok_keychain_service();
        be.insert(variant, "refresh_token", "rt-cn");
        be.clobber_vault_after_set(r#"{"authv:cn_dev:refresh_token":"rt-dev"}"#, 1);

        ensure_unified_migration_with(&be, Region::Cn, false).unwrap();

        let vault = parse_vault(&be.get(shared, "vault").unwrap().unwrap()).unwrap();
        assert_eq!(
            vault.get("authv:cn:refresh_token").map(String::as_str),
            Some("rt-cn"),
            "折叠字段不得被并发整 item 写覆盖丢失"
        );
        assert_eq!(
            vault.get("authv:cn_dev:refresh_token").map(String::as_str),
            Some("rt-dev"),
            "对端字段也不得丢"
        );
        assert!(!be.has(variant, "refresh_token"));
    }

    /// 回归(B1):secret_set 与对端整 item 写竞争 —— 对端陈旧副本(不
    /// 含本次新键)覆盖我们的写;read-back 发现本键缺失,基于对端最新
    /// 写重放后双方键并存。
    #[test]
    fn secret_set_survives_concurrent_clobber() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Cn, false);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        let shared = byok_keychain_service();
        be.insert(
            shared,
            "vault",
            r#"{"authv:cn_dev:refresh_token":"rt-dev"}"#,
        );
        be.clobber_vault_after_set(r#"{"authv:cn_dev:refresh_token":"rt-dev"}"#, 1);

        secret_set_with(
            &be,
            BlobLayout::Unified,
            Region::Cn,
            false,
            "llm_api_key_p_ab12cd34",
            "sk-new",
        )
        .unwrap();

        let vault = parse_vault(&be.get(shared, "vault").unwrap().unwrap()).unwrap();
        assert_eq!(
            vault.get("llm_api_key_p_ab12cd34").map(String::as_str),
            Some("sk-new")
        );
        assert_eq!(
            vault.get("authv:cn_dev:refresh_token").map(String::as_str),
            Some("rt-dev"),
            "对端字段不得被覆盖丢失"
        );
    }

    /// 回归(B1):secret_delete 与对端写竞争 —— 对端陈旧副本把已删键
    /// 带回;read-back 发现键复活,基于最新读重删。
    #[test]
    fn secret_delete_survives_concurrent_clobber() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Cn, false);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        let shared = byok_keychain_service();
        be.insert(
            shared,
            "vault",
            r#"{"authv:cn:search_api_key_tavily":"tv-1","authv:cn_dev:refresh_token":"rt-dev"}"#,
        );
        be.clobber_vault_after_set(
            r#"{"authv:cn:search_api_key_tavily":"tv-1","authv:cn_dev:refresh_token":"rt-dev"}"#,
            1,
        );

        secret_delete_with(
            &be,
            BlobLayout::Unified,
            Region::Cn,
            false,
            "search_api_key_tavily",
        )
        .unwrap();

        let vault = parse_vault(&be.get(shared, "vault").unwrap().unwrap()).unwrap();
        assert!(
            !vault.contains_key("authv:cn:search_api_key_tavily"),
            "已删键不得被并发写复活"
        );
        assert_eq!(
            vault.get("authv:cn_dev:refresh_token").map(String::as_str),
            Some("rt-dev")
        );
    }

    /// 回归(B1):401 compare-then-clear 期间对端并发 rotate 写入新
    /// token —— 校验语义是「死 token 已不在 vault」而非「键不在」,
    /// 新 token 存活,clear 返回 true(死 token 确已清)。本用例覆盖
    /// 「清空唯一键 → 整 item 删除 → 对端写落在 delete 之后」分支。
    #[test]
    fn clear_if_matches_preserves_concurrent_rotate() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Cn, false);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        let shared = byok_keychain_service();
        be.insert(shared, "vault", r#"{"authv:cn:refresh_token":"rt-dead"}"#);
        be.clobber_vault_after_set(r#"{"authv:cn:refresh_token":"rt-new"}"#, 1);

        let cleared = auth_token_clear_if_matches_with(
            &be,
            BlobLayout::Unified,
            Region::Cn,
            false,
            "rt-dead",
        )
        .unwrap();
        assert!(cleared);
        let vault = parse_vault(&be.get(shared, "vault").unwrap().unwrap()).unwrap();
        assert_eq!(
            vault.get("authv:cn:refresh_token").map(String::as_str),
            Some("rt-new"),
            "并发 rotate 的新 token 必须存活"
        );
    }

    /// 回归(B1):对端持续整 item 覆盖(病态场景)—— 有界重试耗尽后
    /// 返回 Err(调用方按 keychain 临时故障处理),不静默丢写。
    #[test]
    fn vault_rmw_retry_exhaustion_returns_err() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Cn, false);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        be.clobber_vault_after_set("{}", usize::MAX);

        let err = secret_set_with(
            &be,
            BlobLayout::Unified,
            Region::Cn,
            false,
            "llm_api_key_p_ab12cd34",
            "sk-new",
        )
        .unwrap_err();
        assert!(
            err.contains("read-back 校验重试耗尽"),
            "耗尽错误须可辨识,实得: {err}"
        );
    }

    /// 回归(2026-10-22 复审 I-1):同键双源(shared blob 现行值 +
    /// variant blob 的 2026-10-07 迁移残留旧副本)折叠时 shared 优先
    /// —— folded 批次构建先到先得,迭代顺序 shared → variant →
    /// refresh,与 2026-10-21 前逐源 or_insert 进 vault 的语义一致。
    #[test]
    fn unified_migration_shared_wins_over_variant_stale_copy() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Intl, true);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        let variant = keychain_service(Region::Intl, true);
        let shared = byok_keychain_service();
        be.insert(shared, "secrets", r#"{"llm_api_key_p_ab12cd34":"sk-new"}"#);
        be.insert(variant, "secrets", r#"{"llm_api_key_p_ab12cd34":"sk-old"}"#);

        ensure_unified_migration_with(&be, Region::Intl, true).unwrap();

        let vault = parse_vault(&be.get(shared, "vault").unwrap().unwrap()).unwrap();
        assert_eq!(
            vault.get("llm_api_key_p_ab12cd34").map(String::as_str),
            Some("sk-new"),
            "同键双源折叠 shared 现行值必须优先"
        );
    }

    /// 回归(2026-10-22 复审 M-2):delete 清空唯一键 → 整 item 删除 →
    /// 对端写落在 delete 之后把已删键带回 → read-back 发现复活 → 重试
    /// 重删,最终条目删除。锁「delete 分支的 read-back 重试」路径。
    #[test]
    fn secret_delete_to_empty_item_survives_clobber_on_delete() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Cn, false);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        let shared = byok_keychain_service();
        be.insert(
            shared,
            "vault",
            r#"{"authv:cn:search_api_key_tavily":"tv-1"}"#,
        );
        be.clobber_vault_after_set(r#"{"authv:cn:search_api_key_tavily":"tv-1"}"#, 1);

        secret_delete_with(
            &be,
            BlobLayout::Unified,
            Region::Cn,
            false,
            "search_api_key_tavily",
        )
        .unwrap();

        assert!(
            !be.has(shared, "vault"),
            "重试重删后 vault 条目应整体消失(空 map = 删条目语义)"
        );
    }

    /// 回归(2026-10-22 复审 M-1):mutate no-op(删不存在的键 / set 已
    /// 相同的值)跳过盲写 —— 盲写落进对端 read→write 窗口会白耗其
    /// read-back 重试预算。用 set_calls 计数锁「零 vault 写」。
    #[test]
    fn vault_rmw_noop_mutate_skips_write() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Cn, false);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        let shared = byok_keychain_service();
        be.insert(
            shared,
            "vault",
            r#"{"authv:cn_dev:refresh_token":"rt-dev","llm_api_key_p_ab12cd34":"sk-1"}"#,
        );
        let before = be.set_calls.load(Ordering::Relaxed);

        // 删除 vault 里不存在的键:no-op,不得发生 vault 写。
        secret_delete_with(
            &be,
            BlobLayout::Unified,
            Region::Cn,
            false,
            "search_api_key_tavily",
        )
        .unwrap();
        // set 与现值相同的值:同。
        secret_set_with(
            &be,
            BlobLayout::Unified,
            Region::Cn,
            false,
            "llm_api_key_p_ab12cd34",
            "sk-1",
        )
        .unwrap();

        assert_eq!(
            be.set_calls.load(Ordering::Relaxed),
            before,
            "no-op mutate 不得写 vault"
        );
        // 内容原样。
        let vault = parse_vault(&be.get(shared, "vault").unwrap().unwrap()).unwrap();
        assert_eq!(vault.len(), 2);
    }

    /// 净空(全新安装 / 迁移完成):全部迁移源 NoEntry 走两轮制置位
    /// (2026-10-22 四轮 review Important #1)—— 首轮干净全 absent 只记录
    /// 不置位(防 Gatekeeper 瞬时 NoEntry 窗口锁存);间隔未满的第二轮仍
    /// 不置位;距首轮 ≥ 最小间隔的第二轮置位,后续调用零后端访问;标记
    /// 置位后即使再出现旧条目也不处理(进程内一次性语义)。
    #[test]
    fn unified_migration_clear_flag_skips_probing() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Intl, true);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        // 首轮:不置位。
        ensure_unified_migration_with(&be, Region::Intl, true).unwrap();
        assert!(
            !UNIFIED_MIGRATION_CLEAR.lock().unwrap().contains(&tag),
            "首轮全 absent 探测不得置位(瞬时窗口防御)"
        );
        // 紧接的第二轮(间隔 < 2s):仍不置位。
        ensure_unified_migration_with(&be, Region::Intl, true).unwrap();
        assert!(
            !UNIFIED_MIGRATION_CLEAR.lock().unwrap().contains(&tag),
            "间隔未满的第二轮不得置位"
        );
        // 首轮时间戳回填到窗口外:第二轮满足间隔,置位。
        mark_first_absent_probe_stale_for_test(tag);
        ensure_unified_migration_with(&be, Region::Intl, true).unwrap();
        assert!(UNIFIED_MIGRATION_CLEAR.lock().unwrap().contains(&tag));
        let set_before = be.set_calls.load(Ordering::Relaxed);
        let get_before = be.get_calls.load(Ordering::Relaxed);
        ensure_unified_migration_with(&be, Region::Intl, true).unwrap();
        assert_eq!(
            be.set_calls.load(Ordering::Relaxed),
            set_before,
            "净空后不得再有写"
        );
        // 2026-10-22 五轮 review Minor 3:净空标记的性能契约是置位后零
        // 后端**读**(探测全是 get)—— 只数 set 测不出「重新引入探测」回归。
        assert_eq!(
            be.get_calls.load(Ordering::Relaxed),
            get_before,
            "净空后不得再有后端读"
        );
    }

    /// 回归(2026-10-22 四轮 review Important #1):瞬时 NoEntry 窗口
    /// (updater 重启后 Gatekeeper 评估期,旧条目对已存在条目瞬时返回
    /// errSecItemNotFound)的首轮探测不锁存 —— 窗口关闭后的第二次访问
    /// (confirm_no_entry 的 +1s 重读同型)重新探测旧源、正常折叠,auth
    /// 不误登出;折叠成功后净空标记照常置位。
    #[test]
    fn unified_migration_transient_absent_first_probe_does_not_latch() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Cn, false);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        let variant = keychain_service(Region::Cn, false);
        // 窗口内:旧条目实际存在但读全部瞬时 NoEntry(fake 里表现为空
        // backend)。首轮 auth 读:全 absent → 不锁存 → Ok(None)(NoEntry,
        // 等 confirm 重读)。
        assert_eq!(
            auth_token_load_with(&be, BlobLayout::Unified, Region::Cn, false).unwrap(),
            None
        );
        assert!(
            !UNIFIED_MIGRATION_CLEAR.lock().unwrap().contains(&tag),
            "首轮全 absent 探测不得置位"
        );
        // 窗口关闭(条目恢复可读):第二次访问重新探测,正常折叠 —— 若
        // 首轮已锁存,这里会跳过探测直接读恒空 vault 返回 None(误登出)。
        be.insert(variant, "refresh_token", "rt-1");
        assert_eq!(
            auth_token_load_with(&be, BlobLayout::Unified, Region::Cn, false).unwrap(),
            Some("rt-1".to_string()),
            "窗口关闭后必须经重新探测折叠旧 token(不误登出)"
        );
        assert!(!be.has(variant, "refresh_token"), "旧条目已折叠删除");
        assert!(
            UNIFIED_MIGRATION_CLEAR.lock().unwrap().contains(&tag),
            "折叠成功(观察到真实内容)后照常置位"
        );
    }

    /// 回归(2026-10-22 五轮 review Minor 4):「干净(t0)→ 不干净(t1)→
    /// 干净(t2)」佐证链断裂 —— 不干净探测(任一源 unreadable / 删除失败)
    /// 作废首轮时间戳,t2 重新记为首轮(不置位),需再一轮距 t2 ≥ 最小
    /// 间隔的干净探测才置位(防「中途一次脏探测被跳过不计」造成的误锁存)。
    #[test]
    fn unified_migration_dirty_probe_breaks_clean_probe_chain() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Intl, true);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        // t0:干净全 absent 首轮 —— 只记录时间戳,不置位。
        ensure_unified_migration_with(&be, Region::Intl, true).unwrap();
        assert!(
            UNIFIED_FIRST_ABSENT_PROBE.lock().unwrap().contains_key(tag),
            "干净首轮必须记录时间戳"
        );
        assert!(!UNIFIED_MIGRATION_CLEAR.lock().unwrap().contains(&tag));
        // t1:不干净探测(per-key 读 Err)→ 佐证链断裂,首轮时间戳作废。
        be.fail_get("channel_wecom_secret");
        ensure_unified_migration_with(&be, Region::Intl, true).unwrap();
        assert!(
            !UNIFIED_FIRST_ABSENT_PROBE.lock().unwrap().contains_key(tag),
            "不干净探测必须作废首轮时间戳"
        );
        assert!(!UNIFIED_MIGRATION_CLEAR.lock().unwrap().contains(&tag));
        // t2:干净探测 —— 重新记为首轮(不置位;若 t0 时间戳未作废,
        // 本轮距 t0 的墙钟会被误当「距首轮」用)。
        be.unfail_get("channel_wecom_secret");
        ensure_unified_migration_with(&be, Region::Intl, true).unwrap();
        assert!(
            UNIFIED_FIRST_ABSENT_PROBE.lock().unwrap().contains_key(tag),
            "t2 必须重新记为首轮"
        );
        assert!(
            !UNIFIED_MIGRATION_CLEAR.lock().unwrap().contains(&tag),
            "t2 距新首轮 < 最小间隔,不得置位"
        );
        // 距 t2 ≥ 最小间隔的干净探测才置位(回填新首轮时间戳模拟)。
        mark_first_absent_probe_stale_for_test(tag);
        ensure_unified_migration_with(&be, Region::Intl, true).unwrap();
        assert!(UNIFIED_MIGRATION_CLEAR.lock().unwrap().contains(&tag));
    }

    /// vault 读写 round-trip;空 map 写入 = 删条目(回「未配置」干净状态,
    /// 同 persist_blob_after_removal 语义);get 路径不容忍坏 JSON。
    #[test]
    fn vault_read_write_roundtrip_and_empty_deletes_item() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Cn, false);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        let shared = byok_keychain_service();

        let mut map = HashMap::new();
        map.insert("authv:cn:refresh_token".to_string(), "rt".to_string());
        write_vault_with(&be, &map).unwrap();
        let loaded = load_vault_with(&be, Region::Cn, false, false).unwrap();
        assert_eq!(loaded, map);

        write_vault_with(&be, &HashMap::new()).unwrap();
        assert!(!be.has(shared, "vault"));

        // 坏 JSON:tolerate=false 报错;tolerate=true 按空 map 继续。
        be.insert(shared, "vault", "not json");
        assert!(load_vault_with(&be, Region::Cn, false, false).is_err());
        assert!(load_vault_with(&be, Region::Cn, false, true)
            .unwrap()
            .is_empty());
    }

    /// 回归(2026-10-22 review Critical #1):variant blob 解析失败时,该源
    /// 不得被删(其中值没进 vault,删了 = 永久丢失),且不得置净空标记;
    /// 其余可读源照常折叠。修复数据后重跑:好内容进 vault、旧条目删除、
    /// 标记置位。
    #[test]
    fn unified_migration_unreadable_variant_blob_is_kept_and_retried() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Cn, false);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        let variant = keychain_service(Region::Cn, false);
        let shared = byok_keychain_service();
        be.insert(variant, "secrets", "not json"); // 坏 blob
        be.insert(variant, "refresh_token", "rt-1");

        ensure_unified_migration_with(&be, Region::Cn, false).unwrap();

        // 可读源(refresh_token)已折叠进 vault。
        let vault = parse_vault(&be.get(shared, "vault").unwrap().unwrap()).unwrap();
        assert_eq!(
            vault.get("authv:cn:refresh_token").map(String::as_str),
            Some("rt-1")
        );
        // 坏 blob 未被删;净空标记未置位(下次访问重试)。
        assert!(be.has(variant, "secrets"), "解析失败的源不得删除");
        assert!(
            !UNIFIED_MIGRATION_CLEAR.lock().unwrap().contains(&tag),
            "有源 unreadable 时不得置净空标记"
        );

        // 修复数据后重跑:好内容进 vault、旧条目删除、标记置位。
        be.insert(variant, "secrets", r#"{"search_api_key_tavily":"tv-1"}"#);
        ensure_unified_migration_with(&be, Region::Cn, false).unwrap();
        let vault = parse_vault(&be.get(shared, "vault").unwrap().unwrap()).unwrap();
        assert_eq!(
            vault
                .get("authv:cn:search_api_key_tavily")
                .map(String::as_str),
            Some("tv-1")
        );
        assert!(!be.has(variant, "secrets"));
        assert!(!be.has(variant, "refresh_token"));
        assert!(UNIFIED_MIGRATION_CLEAR.lock().unwrap().contains(&tag));
    }

    /// 回归(2026-10-22 review Important #1):per-key 遗留读 Err(如 ACL
    /// 拒绝)时,该条目不得被删、不得置净空标记;读恢复后重跑完成折叠。
    #[test]
    fn unified_migration_per_key_read_error_keeps_entry_and_clear_flag_unset() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Intl, false);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        let variant = keychain_service(Region::Intl, false);
        let shared = byok_keychain_service();
        be.insert(variant, "channel_wecom_secret", "wsec-1"); // per-key 遗留
        be.insert(variant, "refresh_token", "rt-1"); // 让折叠路径执行
        be.fail_get("channel_wecom_secret");

        ensure_unified_migration_with(&be, Region::Intl, false).unwrap();

        // refresh_token 照常折叠;读失败的 per-key 条目未被删;标记未置位。
        let vault = parse_vault(&be.get(shared, "vault").unwrap().unwrap()).unwrap();
        assert_eq!(
            vault.get("authv:intl:refresh_token").map(String::as_str),
            Some("rt-1")
        );
        assert!(
            be.has(variant, "channel_wecom_secret"),
            "读失败的 per-key 条目不得删除"
        );
        assert!(
            !UNIFIED_MIGRATION_CLEAR.lock().unwrap().contains(&tag),
            "per-key 读 Err 时不得置净空标记"
        );

        // 读恢复后重跑:遗留折叠进 vault、旧条目删除、标记置位。
        be.unfail_get("channel_wecom_secret");
        ensure_unified_migration_with(&be, Region::Intl, false).unwrap();
        let vault = parse_vault(&be.get(shared, "vault").unwrap().unwrap()).unwrap();
        assert_eq!(
            vault
                .get("authv:intl:channel_wecom_secret")
                .map(String::as_str),
            Some("wsec-1")
        );
        assert!(!be.has(variant, "channel_wecom_secret"));
        assert!(UNIFIED_MIGRATION_CLEAR.lock().unwrap().contains(&tag));
    }

    /// 回归(2026-10-22 终审 Important 1):旧源读 Err(用户对旧 item 的
    /// ACL 弹窗点「拒绝」)不得拖垮 vault —— 该源跳过、不删、不置净空
    /// 标记,其余源照常折叠,vault 读写照常;读恢复后重跑完成折叠。
    #[test]
    fn unified_migration_variant_blob_read_error_does_not_poison_vault() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Cn, false);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        let variant = keychain_service(Region::Cn, false);
        let shared = byok_keychain_service();
        be.insert(variant, "secrets", r#"{"search_api_key_tavily":"tv-1"}"#);
        be.insert(variant, "refresh_token", "rt-1");
        be.insert(shared, "secrets", r#"{"llm_api_key_p_ab12cd34":"sk-1"}"#);
        // variant blob 读拒绝(scoped:shared 的同名 `secrets` 不受影响)。
        be.fail_get_scoped(variant, "secrets");

        // vault 读写不受影响(get 即触发迁移):其余源照常折叠。
        assert_eq!(
            secret_get_with(
                &be,
                BlobLayout::Unified,
                Region::Cn,
                false,
                "llm_api_key_p_ab12cd34"
            )
            .unwrap()
            .as_deref(),
            Some("sk-1")
        );
        let vault = parse_vault(&be.get(shared, "vault").unwrap().unwrap()).unwrap();
        assert_eq!(
            vault.get("authv:cn:refresh_token").map(String::as_str),
            Some("rt-1")
        );
        // 读失败的源未被删;净空标记未置位(下次访问重试)。
        assert!(be.has(variant, "secrets"), "读失败的源不得删除");
        assert!(!UNIFIED_MIGRATION_CLEAR.lock().unwrap().contains(&tag));

        // 读恢复后重跑:该源折叠、删除,标记置位。
        be.unfail_get_scoped(variant, "secrets");
        ensure_unified_migration_with(&be, Region::Cn, false).unwrap();
        let vault = parse_vault(&be.get(shared, "vault").unwrap().unwrap()).unwrap();
        assert_eq!(
            vault
                .get("authv:cn:search_api_key_tavily")
                .map(String::as_str),
            Some("tv-1")
        );
        assert!(!be.has(variant, "secrets"));
        assert!(UNIFIED_MIGRATION_CLEAR.lock().unwrap().contains(&tag));
    }

    /// 回归(2026-10-22 终审 Important 1):legacy refresh_token 读 Err 同
    /// 语义 —— 不删该条目、不置标记,其余源与 vault 照常可用。
    /// 2026-10-22 三轮 review I-1 起,该状态下 auth_token_load 返回 Err
    /// (临时故障,不误判 NoEntry 登出)而非 Ok(None)。
    #[test]
    fn unified_migration_refresh_read_error_keeps_entry_and_vault_usable() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Intl, true);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        let variant = keychain_service(Region::Intl, true);
        let shared = byok_keychain_service();
        be.insert(variant, "refresh_token", "rt-1");
        be.insert(shared, "secrets", r#"{"llm_api_key_p_ab12cd34":"sk-1"}"#);
        be.fail_get("refresh_token");

        // auth token 读路径:vault 可用(其余源照常折叠);refresh 源
        // unreadable → Err(临时故障),而非 Ok(None)(NoEntry → 登出)。
        assert!(
            auth_token_load_with(&be, BlobLayout::Unified, Region::Intl, true).is_err(),
            "refresh 源 unreadable 时 load 必须返回 Err(临时故障语义)"
        );
        let vault = parse_vault(&be.get(shared, "vault").unwrap().unwrap()).unwrap();
        assert_eq!(
            vault.get("llm_api_key_p_ab12cd34").map(String::as_str),
            Some("sk-1")
        );
        assert!(
            be.has(variant, "refresh_token"),
            "读失败的 refresh 条目不得删除"
        );
        assert!(!UNIFIED_MIGRATION_CLEAR.lock().unwrap().contains(&tag));

        // 读恢复后重跑:refresh 折叠、删除,标记置位,load 恢复正常返回。
        be.unfail_get("refresh_token");
        ensure_unified_migration_with(&be, Region::Intl, true).unwrap();
        let vault = parse_vault(&be.get(shared, "vault").unwrap().unwrap()).unwrap();
        assert_eq!(
            vault
                .get("authv:intl_dev:refresh_token")
                .map(String::as_str),
            Some("rt-1")
        );
        assert!(!be.has(variant, "refresh_token"));
        assert!(UNIFIED_MIGRATION_CLEAR.lock().unwrap().contains(&tag));
        assert_eq!(
            auth_token_load_with(&be, BlobLayout::Unified, Region::Intl, true).unwrap(),
            Some("rt-1".to_string()),
            "允许后 load 恢复正常"
        );
    }

    /// 回归(2026-10-22 三轮 review I-1):refresh 源 unreadable 的
    /// 「Err 而非 Ok(None)」只在 **vault 无 token** 时生效;vault 已有
    /// 权威值时(残留旧条目读被拒)照常返回,不受 unreadable 标记影响。
    #[test]
    fn unified_auth_token_load_prefers_vault_value_despite_refresh_unreadable() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Cn, false);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        let variant = keychain_service(Region::Cn, false);
        let shared = byok_keychain_service();
        // vault 已有权威值 + legacy 同值残留(迁移删旧失败的现场),且
        // legacy 源读被拒。
        be.insert(shared, "vault", r#"{"authv:cn:refresh_token":"rt-vault"}"#);
        be.insert(variant, "refresh_token", "rt-vault");
        be.fail_get("refresh_token");

        assert_eq!(
            auth_token_load_with(&be, BlobLayout::Unified, Region::Cn, false).unwrap(),
            Some("rt-vault".to_string()),
            "vault 有 token 时不受 legacy 源 unreadable 影响"
        );
        //  unreadable 标记已置位(供 vault 无 token 路径判定),但本路径
        // 先命中 vault 值直接返回。
        assert!(UNIFIED_REFRESH_UNREADABLE.lock().unwrap().contains(&tag));

        // 允许后重跑:折叠(or_insert 不覆盖 vault 值)、删旧、标记摘除,
        // 此后 vault 无 token 场景也回到 Ok(None) 真未登录语义。
        be.unfail_get("refresh_token");
        auth_token_clear_with(&be, BlobLayout::Unified, Region::Cn, false).unwrap();
        assert_eq!(
            auth_token_load_with(&be, BlobLayout::Unified, Region::Cn, false).unwrap(),
            None,
            "旧源可读已迁空后,vault 无 token = 真未登录 Ok(None)"
        );
        assert!(!UNIFIED_REFRESH_UNREADABLE.lock().unwrap().contains(&tag));
    }

    /// 回归(2026-10-22 终审 Important 2a+2b):迁移删旧失败 → 净空标记不
    /// 置位(后续访问持续重试删除);secret_delete 补删 legacy 旧位后,模拟
    /// 跨 boot(清进程内净空标记)再触发迁移,已删 key 不得被 or_insert
    /// 复活。
    #[test]
    fn unified_secret_delete_after_failed_legacy_delete_does_not_resurrect() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Cn, true);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        let variant = keychain_service(Region::Cn, true);
        let shared = byok_keychain_service();
        be.insert(variant, "channel_wecom_secret", "wsec-1"); // per-key 遗留
        be.insert(variant, "refresh_token", "rt-1"); // 让折叠路径执行
        be.fail_delete("channel_wecom_secret");

        // 迁移:值折叠进 vault,但 legacy 删除失败 → 净空标记不置位(2a)。
        ensure_unified_migration_with(&be, Region::Cn, true).unwrap();
        let vault = parse_vault(&be.get(shared, "vault").unwrap().unwrap()).unwrap();
        assert_eq!(
            vault
                .get("authv:cn_dev:channel_wecom_secret")
                .map(String::as_str),
            Some("wsec-1")
        );
        assert!(be.has(variant, "channel_wecom_secret"), "删失败的旧位残留");
        assert!(
            !UNIFIED_MIGRATION_CLEAR.lock().unwrap().contains(&tag),
            "删失败不得置净空标记"
        );

        // 删除路径(legacy 删除已恢复):secret_delete 补删 legacy 旧位(2b)。
        be.unfail_delete("channel_wecom_secret");
        secret_delete_with(
            &be,
            BlobLayout::Unified,
            Region::Cn,
            true,
            "channel_wecom_secret",
        )
        .unwrap();
        assert!(!be.has(variant, "channel_wecom_secret"));
        assert_eq!(
            secret_get_with(
                &be,
                BlobLayout::Unified,
                Region::Cn,
                true,
                "channel_wecom_secret"
            )
            .unwrap(),
            None
        );

        // 模拟跨 boot:清进程内净空标记再触发迁移 —— 已删 key 不得复活。
        reset_unified_migration_clear_for_test(tag);
        ensure_unified_migration_with(&be, Region::Cn, true).unwrap();
        assert_eq!(
            secret_get_with(
                &be,
                BlobLayout::Unified,
                Region::Cn,
                true,
                "channel_wecom_secret"
            )
            .unwrap(),
            None,
            "已删 key 不得被迁移复活"
        );
        // refresh_token 在首轮迁移已折叠且未被删,仍在 vault。
        assert_eq!(
            auth_token_load_with(&be, BlobLayout::Unified, Region::Cn, true).unwrap(),
            Some("rt-1".to_string())
        );
    }

    /// 回归(2026-10-22 二审 Important 1,variant blob 形态):迁移删
    /// **variant blob 条目**失败时,已折叠键被剥掉重写(残留剥空),而非
    /// 原样保留 —— 用户随后删除该 whitelist key,模拟跨 boot(清净空标记)
    /// 再迁移,已删 key 不得被 or_insert 复活;残留空条目由
    /// nothing_to_fold 分支兜底删除。
    #[test]
    fn unified_migration_variant_blob_delete_failure_strips_folded_keys_no_resurrect() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Intl, false);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        let variant = keychain_service(Region::Intl, false);
        let shared = byok_keychain_service();
        be.insert(variant, "secrets", r#"{"search_api_key_tavily":"tv-1"}"#);
        be.fail_delete("secrets");

        // 迁移:值折叠进 vault;blob 删除失败 → 剥字段重写(残留剥空),
        // 净空标记不置位(残留条目待下次访问删除)。
        ensure_unified_migration_with(&be, Region::Intl, false).unwrap();
        let vault = parse_vault(&be.get(shared, "vault").unwrap().unwrap()).unwrap();
        assert_eq!(
            vault
                .get("authv:intl:search_api_key_tavily")
                .map(String::as_str),
            Some("tv-1")
        );
        let residual = be
            .get(variant, "secrets")
            .unwrap()
            .expect("删失败的残留 blob 仍在");
        assert!(
            parse_blob(&residual).unwrap().is_empty(),
            "残留 blob 必须剥空(无可复活内容)"
        );
        assert!(
            !UNIFIED_MIGRATION_CLEAR.lock().unwrap().contains(&tag),
            "残留条目未删净,不得置净空标记"
        );

        // 用户删除该 key(blob 删除仍失败):vault 字段移除。
        secret_delete_with(
            &be,
            BlobLayout::Unified,
            Region::Intl,
            false,
            "search_api_key_tavily",
        )
        .unwrap();
        assert_eq!(
            secret_get_with(
                &be,
                BlobLayout::Unified,
                Region::Intl,
                false,
                "search_api_key_tavily"
            )
            .unwrap(),
            None
        );

        // 模拟跨 boot:清进程内净空标记再触发迁移 —— 已删 key 不得复活;
        // 删除已恢复,残留空条目由 nothing_to_fold 兜底删除。
        be.unfail_delete("secrets");
        reset_unified_migration_clear_for_test(tag);
        ensure_unified_migration_with(&be, Region::Intl, false).unwrap();
        assert_eq!(
            secret_get_with(
                &be,
                BlobLayout::Unified,
                Region::Intl,
                false,
                "search_api_key_tavily"
            )
            .unwrap(),
            None,
            "已删 key 不得被迁移复活"
        );
        assert!(!be.has(variant, "secrets"), "剥空的残留应由兜底删除");
        assert!(UNIFIED_MIGRATION_CLEAR.lock().unwrap().contains(&tag));
    }

    /// 回归(2026-10-22 二审 Important 1,shared blob 形态):迁移删
    /// **共享 BYOK blob 条目**失败时,已折叠 profile key 同样被剥掉重写;
    /// 用户随后删除该 profile key,模拟跨 boot 再迁移不得复活。
    #[test]
    fn unified_migration_shared_blob_delete_failure_strips_profile_key_no_resurrect() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Cn, false);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        let shared = byok_keychain_service();
        be.insert(shared, "secrets", r#"{"llm_api_key_p_ab12cd34":"sk-1"}"#);
        be.fail_delete("secrets");

        ensure_unified_migration_with(&be, Region::Cn, false).unwrap();
        let vault = parse_vault(&be.get(shared, "vault").unwrap().unwrap()).unwrap();
        assert_eq!(
            vault.get("llm_api_key_p_ab12cd34").map(String::as_str),
            Some("sk-1")
        );
        let residual = be
            .get(shared, "secrets")
            .unwrap()
            .expect("删失败的残留 blob 仍在");
        assert!(
            parse_blob(&residual).unwrap().is_empty(),
            "残留 blob 必须剥空(无可复活内容)"
        );
        assert!(!UNIFIED_MIGRATION_CLEAR.lock().unwrap().contains(&tag));

        // 用户删除该 profile key:vault 字段移除。
        secret_delete_with(
            &be,
            BlobLayout::Unified,
            Region::Cn,
            false,
            "llm_api_key_p_ab12cd34",
        )
        .unwrap();
        assert_eq!(
            secret_get_with(
                &be,
                BlobLayout::Unified,
                Region::Cn,
                false,
                "llm_api_key_p_ab12cd34"
            )
            .unwrap(),
            None
        );

        // 模拟跨 boot:已删 profile key 不得复活;残留空条目兜底删除。
        be.unfail_delete("secrets");
        reset_unified_migration_clear_for_test(tag);
        ensure_unified_migration_with(&be, Region::Cn, false).unwrap();
        assert_eq!(
            secret_get_with(
                &be,
                BlobLayout::Unified,
                Region::Cn,
                false,
                "llm_api_key_p_ab12cd34"
            )
            .unwrap(),
            None,
            "已删 profile key 不得被迁移复活"
        );
        assert!(!be.has(shared, "secrets"), "剥空的残留应由兜底删除");
        assert!(UNIFIED_MIGRATION_CLEAR.lock().unwrap().contains(&tag));
    }

    /// 回归(2026-10-22 终审 Important 2b):Unified auth_token_clear 的
    /// legacy 删除失败累积返回(对齐 Legacy 语义 —— 静默吞错会留死 token
    /// 假登出,且残留会被下次迁移折回 vault 复活重放)。vault 权威位已清,
    /// 恢复后重试成功。
    #[test]
    fn unified_auth_token_clear_reports_legacy_delete_failure() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Cn, false);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        auth_token_store_with(&be, BlobLayout::Unified, Region::Cn, false, "rt-1").unwrap();

        be.fail_delete("refresh_token");
        assert!(
            auth_token_clear_with(&be, BlobLayout::Unified, Region::Cn, false).is_err(),
            "legacy 删除失败必须返回 Err"
        );
        // vault 权威位已清(唯一字段移除后 vault 条目整体删除)。
        assert_eq!(
            auth_token_load_with(&be, BlobLayout::Unified, Region::Cn, false).unwrap(),
            None
        );
        be.unfail_delete("refresh_token");
        auth_token_clear_with(&be, BlobLayout::Unified, Region::Cn, false).unwrap();
    }

    /// 回归(2026-10-22 终审 Important 2b):clear_if_matches 匹配臂的
    /// legacy 死 token 删除失败同样上抛(I-1 防御的清理不完整 = 清理失败,
    /// 调用方记 warn 并在后续 401 周期重试);不匹配臂不动 legacy(既有
    /// I-1 测试覆盖)。
    #[test]
    fn unified_auth_token_clear_if_matches_reports_legacy_delete_failure() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Cn, true);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        let variant = keychain_service(Region::Cn, true);
        let shared = byok_keychain_service();
        // 先在空 backend 上跑迁移置净空标记(同既有 I-1 测试的布置),
        // 再布「vault 权威值 + legacy 同值残留」现场。两轮制(2026-10-22
        // 四轮 review Important #1)下首轮全 absent 不置位,回填首轮时间戳
        // 后第二轮置位。
        load_vault_with(&be, Region::Cn, true, false).unwrap();
        mark_first_absent_probe_stale_for_test(tag);
        load_vault_with(&be, Region::Cn, true, false).unwrap();
        assert!(UNIFIED_MIGRATION_CLEAR.lock().unwrap().contains(&tag));
        be.insert(
            shared,
            "vault",
            r#"{"authv:cn_dev:refresh_token":"rt-dead"}"#,
        );
        be.insert(variant, "refresh_token", "rt-dead");
        be.fail_delete("refresh_token");

        assert!(
            auth_token_clear_if_matches_with(&be, BlobLayout::Unified, Region::Cn, true, "rt-dead")
                .is_err(),
            "legacy 死 token 删除失败必须上抛"
        );
        // vault 权威位已清(唯一字段移除后 vault 条目整体删除),legacy
        // 残留(删除被拒)。
        assert!(!be.has(shared, "vault"));
        assert!(be.has(variant, "refresh_token"));
    }

    /// 回归(2026-10-22 终审 Minor 2):nothing_to_fold 分支删除「已读成功
    /// 且内容已知为空」的 legacy blob —— 残留空 item 会被每个新进程重读
    /// (净空标记是进程内的),ACL 未授权时每次 boot 白弹一次。
    #[test]
    fn unified_migration_deletes_empty_legacy_blobs() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Intl, false);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        let variant = keychain_service(Region::Intl, false);
        let shared = byok_keychain_service();
        be.insert(variant, "secrets", "{}");
        be.insert(shared, "secrets", "{}");

        ensure_unified_migration_with(&be, Region::Intl, false).unwrap();

        assert!(!be.has(variant, "secrets"), "已知为空的 legacy blob 应删除");
        assert!(!be.has(shared, "secrets"));
        assert!(UNIFIED_MIGRATION_CLEAR.lock().unwrap().contains(&tag));
    }

    /// auth token API(Unified):store/load/clear round-trip;load 未配置 =
    /// Ok(None)(调用方区分「未登录」与「keychain 故障」的契约)。
    #[test]
    fn unified_auth_token_store_load_clear_roundtrip() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Cn, false);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        assert_eq!(
            auth_token_load_with(&be, BlobLayout::Unified, Region::Cn, false).unwrap(),
            None
        );
        auth_token_store_with(&be, BlobLayout::Unified, Region::Cn, false, "rt-1").unwrap();
        assert_eq!(
            auth_token_load_with(&be, BlobLayout::Unified, Region::Cn, false).unwrap(),
            Some("rt-1".to_string())
        );
        // variant 隔离:Intl 读不到 Cn 的 token。
        assert_eq!(
            auth_token_load_with(&be, BlobLayout::Unified, Region::Intl, false).unwrap(),
            None
        );
        auth_token_clear_with(&be, BlobLayout::Unified, Region::Cn, false).unwrap();
        assert_eq!(
            auth_token_load_with(&be, BlobLayout::Unified, Region::Cn, false).unwrap(),
            None
        );
    }

    /// compare-then-clear(Unified):匹配才清;不匹配(并发 rotate 成新
    /// token)不动;未配置不清。同一把 SECRET_BLOB_LOCK 内完成
    /// read-compare-write(spec §4.4)。
    #[test]
    fn unified_auth_token_clear_if_matches_only_clears_dead_token() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Intl, true);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        auth_token_store_with(&be, BlobLayout::Unified, Region::Intl, true, "rt-dead").unwrap();
        // 不匹配:不动。
        assert!(!auth_token_clear_if_matches_with(
            &be,
            BlobLayout::Unified,
            Region::Intl,
            true,
            "rt-other"
        )
        .unwrap());
        assert_eq!(
            auth_token_load_with(&be, BlobLayout::Unified, Region::Intl, true).unwrap(),
            Some("rt-dead".to_string())
        );
        // 匹配:清。
        assert!(auth_token_clear_if_matches_with(
            &be,
            BlobLayout::Unified,
            Region::Intl,
            true,
            "rt-dead"
        )
        .unwrap());
        assert_eq!(
            auth_token_load_with(&be, BlobLayout::Unified, Region::Intl, true).unwrap(),
            None
        );
        // 未配置:Ok(false)。
        assert!(!auth_token_clear_if_matches_with(
            &be,
            BlobLayout::Unified,
            Region::Intl,
            true,
            "rt-dead"
        )
        .unwrap());
    }

    /// 回归(2026-10-22 终审 I-1):Unified 匹配清除必须顺带删 legacy 同值
    /// 残留 —— 升级首次迁移删旧条目失败(ACL 拒绝)的场景,legacy 死 token
    /// 不清会在下次 boot(新进程、净空标记为空)被迁移 or_insert 回 vault
    /// 复活重放(重放 revoked token 会触发 family revoke)。不匹配时
    /// legacy 条目不动(vault 可能持有并发 rotate 的新 token)。
    #[test]
    fn unified_auth_token_clear_if_matches_deletes_legacy_dead_token_copy() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Cn, true);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        let variant = keychain_service(Region::Cn, true);
        let shared = byok_keychain_service();
        // 先在空 backend 上跑迁移(置净空标记)—— 否则下方 seed 的
        // legacy 残留会在 clear_if_matches 内部被迁移先折叠+删除,测不到
        // 「迁移删旧失败」的目标现场。两轮制(2026-10-22 四轮 review
        // Important #1)下首轮全 absent 不置位,回填首轮时间戳后第二轮
        // 置位。
        load_vault_with(&be, Region::Cn, true, false).unwrap();
        mark_first_absent_probe_stale_for_test(tag);
        load_vault_with(&be, Region::Cn, true, false).unwrap();
        assert!(UNIFIED_MIGRATION_CLEAR.lock().unwrap().contains(&tag));
        // vault 已有权威值 + legacy 同值残留(迁移删旧失败的现场);
        // access_token 遗留一并 seed(2026-10-22 二审 Minor 2:匹配臂
        // 应与 auth_token_clear 对称清 access 残留)。
        be.insert(
            shared,
            "vault",
            r#"{"authv:cn_dev:refresh_token":"rt-dead"}"#,
        );
        be.insert(variant, "refresh_token", "rt-dead");
        be.insert(variant, "access_token", "at-legacy");

        // 匹配:清 vault 字段(唯一字段移除后 vault 条目整体删除,同
        // write_vault_with 空 map = 删条目语义),legacy 残留一并删除
        // (跨 boot 复活防御;含 access_token 遗留)。
        assert!(auth_token_clear_if_matches_with(
            &be,
            BlobLayout::Unified,
            Region::Cn,
            true,
            "rt-dead"
        )
        .unwrap());
        assert_eq!(
            auth_token_load_with(&be, BlobLayout::Unified, Region::Cn, true).unwrap(),
            None
        );
        assert!(
            !be.has(variant, "refresh_token"),
            "legacy 死 token 残留必须一并删除"
        );
        assert!(
            !be.has(variant, "access_token"),
            "legacy access_token 遗留必须一并删除"
        );

        // 重建现场,不匹配:vault 与 legacy 都不动。
        be.insert(
            shared,
            "vault",
            r#"{"authv:cn_dev:refresh_token":"rt-new"}"#,
        );
        be.insert(variant, "refresh_token", "rt-dead");
        assert!(!auth_token_clear_if_matches_with(
            &be,
            BlobLayout::Unified,
            Region::Cn,
            true,
            "rt-dead"
        )
        .unwrap());
        assert!(
            be.has(variant, "refresh_token"),
            "不匹配时 legacy 条目不得动"
        );
        let vault = parse_vault(&be.get(shared, "vault").unwrap().unwrap()).unwrap();
        assert_eq!(
            vault.get("authv:cn_dev:refresh_token").map(String::as_str),
            Some("rt-new")
        );
    }

    /// Legacy 布局(Windows 语义,macOS host 显式参数覆盖):读写删走
    /// variant service 的 refresh_token 单条目;clear 顺带清 access 遗留。
    #[test]
    fn legacy_auth_token_uses_variant_refresh_item() {
        let be = FakeSecretsBackend::new();
        let variant = keychain_service(Region::Cn, false);
        auth_token_store_with(&be, BlobLayout::Legacy, Region::Cn, false, "rt-1").unwrap();
        assert!(be.has(variant, "refresh_token"));
        assert!(
            !be.has(byok_keychain_service(), "vault"),
            "Legacy 不碰 vault"
        );
        assert_eq!(
            auth_token_load_with(&be, BlobLayout::Legacy, Region::Cn, false).unwrap(),
            Some("rt-1".to_string())
        );
        be.insert(variant, "access_token", "at-legacy");
        auth_token_clear_with(&be, BlobLayout::Legacy, Region::Cn, false).unwrap();
        assert!(!be.has(variant, "refresh_token"));
        assert!(!be.has(variant, "access_token"));
    }

    /// service 路由决策(Phase 3 Task 1,2026-10-17 主线裁决):OAuth token
    /// 走**跨 variant 共享**命名空间(com.kaya.byok,与 per-entry BYOK key
    /// 同 service)—— 统一模型库全 variant 共享,provider 的 token 与其
    /// api_key 是同一对象类别的凭据;region / staging 不参与路由。
    #[test]
    fn oauth_token_storage_uses_shared_byok_namespace() {
        assert_eq!(oauth_service(Region::Cn, false), byok_keychain_service());
        for region in [Region::Cn, Region::Intl] {
            for staging in [true, false] {
                assert_eq!(
                    oauth_service(region, staging),
                    byok_keychain_service(),
                    "OAuth token 必须与 BYOK key 同共享命名空间"
                );
                assert_ne!(
                    oauth_service(region, staging),
                    keychain_service(region, staging),
                    "不得回落到 variant 隔离命名空间"
                );
            }
        }
    }

    /// 同 service 内 account 命名空间不相交(共享命名空间碰撞审查):
    /// OAuth 逻辑键 / Windows 分片名 vs BYOK key 前缀 vs 通用 blob 账户名
    /// (`secrets` / `secrets.N`)三族前缀互斥;且没有任何代码全量枚举
    /// service(通用删除只扫 `secrets` / `secrets.N`,OAuth 删除只扫
    /// `llm_oauth_*`),共享命名空间并存无碰撞。
    #[test]
    fn oauth_accounts_are_disjoint_from_byok_and_blob_accounts() {
        let oauth = oauth_account("p_ab12cd34");
        assert!(oauth.starts_with(OAUTH_KEY_PREFIX));
        assert!(!oauth.starts_with("llm_api_key_"));
        assert_ne!(oauth, SECRETS_BLOB_ACCOUNT);
        for slot in 0..OAUTH_GENERATION_SLOTS {
            for i in [0usize, 1, MAX_OAUTH_CHUNKS - 1] {
                let chunk = oauth_chunk_account(&oauth, slot, i);
                assert!(chunk.starts_with(OAUTH_KEY_PREFIX));
                assert!(!chunk.starts_with("llm_api_key_"));
                assert_ne!(chunk, SECRETS_BLOB_ACCOUNT);
                assert_ne!(chunk, shard_account(1));
            }
        }
        assert!(!SECRETS_BLOB_ACCOUNT.starts_with(OAUTH_KEY_PREFIX));
        assert!(!shard_account(1).starts_with(OAUTH_KEY_PREFIX));
    }

    /// 内部 API round-trip(两种存储模式):写入 → 读出 → 删除;未配置
    /// provider 读 = None;分代模式删除后零残留。
    #[test]
    fn oauth_token_set_get_delete_round_trip_both_modes() {
        for mode in [OAuthStorageMode::Single, OAuthStorageMode::Generation] {
            let kc = FakeOAuthKeychain::new();
            let bundle = test_bundle();
            oauth_token_set_with(&kc, "p_ab12cd34", mode, &bundle).unwrap();
            assert_eq!(
                oauth_token_get_with(&kc, "p_ab12cd34", mode).unwrap(),
                Some(bundle.clone()),
                "{mode:?}"
            );
            assert_eq!(oauth_token_get_with(&kc, "p_deadbeef", mode).unwrap(), None);
            oauth_token_delete_with(&kc, "p_ab12cd34", mode).unwrap();
            assert_eq!(oauth_token_get_with(&kc, "p_ab12cd34", mode).unwrap(), None);
            if mode == OAuthStorageMode::Generation {
                assert!(kc.map.borrow().is_empty(), "删除后不得残留 manifest / 分片");
            }
        }
    }

    /// Windows 长双 JWT(>2560 UTF-16 单元)必须分片:分片读写往返无损、
    /// 每片 ≤ 预算、manifest 单条目放得下。
    #[test]
    fn oauth_windows_long_double_jwt_round_trips_across_chunks() {
        let kc = FakeOAuthKeychain::new();
        let bundle = OAuthTokenBundle {
            access_token: format!("eyJhbGciOi.{}.sig", "a".repeat(2000)),
            refresh_token: format!("eyJhbGciOi.{}.sig", "b".repeat(2000)),
            ..test_bundle()
        };
        let text = serde_json::to_string(&bundle).unwrap();
        assert!(
            text.encode_utf16().count() > 2560,
            "测试前提:包超 Windows 单条目上限量级"
        );
        oauth_token_set_with(&kc, "p_ab12cd34", OAuthStorageMode::Generation, &bundle).unwrap();
        let map = kc.map.borrow();
        let base = oauth_account("p_ab12cd34");
        let chunk_accounts: Vec<&String> = map.keys().filter(|k| *k != &base).collect();
        assert!(
            chunk_accounts.len() > 1,
            "双 JWT 包必须分片,实际 {} 片",
            chunk_accounts.len()
        );
        for k in &chunk_accounts {
            assert!(
                map[*k].encode_utf16().count() <= OAUTH_CHUNK_BUDGET_CHARS,
                "分片超预算: {k}"
            );
        }
        assert!(
            map[&base].encode_utf16().count() <= OAUTH_CHUNK_BUDGET_CHARS,
            "manifest 必须放进单条目"
        );
        drop(map);
        assert_eq!(
            oauth_token_get_with(&kc, "p_ab12cd34", OAuthStorageMode::Generation).unwrap(),
            Some(bundle)
        );
    }

    /// Windows 写入中断(分片写中途失败,manifest 未提交)→ 旧代仍可读;
    /// 恢复后重试新值落定。
    #[test]
    fn oauth_windows_interrupted_write_keeps_old_generation_readable() {
        let kc = FakeOAuthKeychain::new();
        let old = test_bundle();
        oauth_token_set_with(&kc, "p_ab12cd34", OAuthStorageMode::Generation, &old).unwrap();
        let new = OAuthTokenBundle {
            access_token: "new-access".to_string(),
            refresh_token: "new-refresh".to_string(),
            ..test_bundle()
        };
        kc.fail_next_set();
        assert!(
            oauth_token_set_with(&kc, "p_ab12cd34", OAuthStorageMode::Generation, &new).is_err()
        );
        assert_eq!(
            oauth_token_get_with(&kc, "p_ab12cd34", OAuthStorageMode::Generation).unwrap(),
            Some(old),
            "写入失败不得让旧代不可读"
        );
        kc.fail_set_from.set(None);
        oauth_token_set_with(&kc, "p_ab12cd34", OAuthStorageMode::Generation, &new).unwrap();
        assert_eq!(
            oauth_token_get_with(&kc, "p_ab12cd34", OAuthStorageMode::Generation).unwrap(),
            Some(new)
        );
    }

    /// Windows manifest 提交那一步失败:manifest 未被覆盖 → 旧代仍可读。
    #[test]
    fn oauth_windows_manifest_commit_failure_keeps_old_generation_readable() {
        let kc = FakeOAuthKeychain::new();
        let old = test_bundle();
        oauth_token_set_with(&kc, "p_ab12cd34", OAuthStorageMode::Generation, &old).unwrap();
        // 小包 = 1 片:下一次 set(新代分片)成功,再下一次(manifest)失败。
        let new = OAuthTokenBundle {
            access_token: "n".to_string(),
            ..test_bundle()
        };
        kc.fail_set_after_next();
        assert!(
            oauth_token_set_with(&kc, "p_ab12cd34", OAuthStorageMode::Generation, &new).is_err()
        );
        assert_eq!(
            oauth_token_get_with(&kc, "p_ab12cd34", OAuthStorageMode::Generation).unwrap(),
            Some(old)
        );
    }

    /// 不完整代 / 被篡改代 / manifest 损坏 fail-closed:绝不部分读出,
    /// 也绝不把不可读代当「未登录」。
    #[test]
    fn oauth_windows_incomplete_or_tampered_generation_fails_closed() {
        let kc = FakeOAuthKeychain::new();
        let bundle = test_bundle();
        oauth_token_set_with(&kc, "p_ab12cd34", OAuthStorageMode::Generation, &bundle).unwrap();
        let base = oauth_account("p_ab12cd34");
        let chunk = kc
            .accounts()
            .into_iter()
            .find(|k| k != &base)
            .expect("应有分片");
        let manifest = kc.map.borrow()[&base].clone();
        let chunk_value = kc.map.borrow()[&chunk].clone();
        // ① 分片缺失
        kc.map.borrow_mut().remove(&chunk);
        assert!(oauth_token_get_with(&kc, "p_ab12cd34", OAuthStorageMode::Generation).is_err());
        kc.map
            .borrow_mut()
            .insert(chunk.clone(), chunk_value.clone());
        // ② 分片被篡改(哈希不匹配)
        kc.map
            .borrow_mut()
            .insert(chunk.clone(), format!("{chunk_value}x"));
        assert!(oauth_token_get_with(&kc, "p_ab12cd34", OAuthStorageMode::Generation).is_err());
        kc.map.borrow_mut().insert(chunk, chunk_value);
        // ③ manifest 本体损坏
        kc.map
            .borrow_mut()
            .insert(base.clone(), "not json".to_string());
        assert!(oauth_token_get_with(&kc, "p_ab12cd34", OAuthStorageMode::Generation).is_err());
        // ④ 恢复 manifest → 读回原值(前面篡改均已还原)
        kc.map.borrow_mut().insert(base, manifest);
        assert_eq!(
            oauth_token_get_with(&kc, "p_ab12cd34", OAuthStorageMode::Generation).unwrap(),
            Some(bundle)
        );
    }

    /// 超上限 token 包 fail-closed 拒写,且不破坏已存旧包;错误消息零
    /// token 片段。
    #[test]
    fn oauth_over_limit_bundle_fails_closed_and_keeps_existing() {
        let kc = FakeOAuthKeychain::new();
        let old = test_bundle();
        oauth_token_set_with(&kc, "p_ab12cd34", OAuthStorageMode::Single, &old).unwrap();
        let huge = OAuthTokenBundle {
            access_token: "a".repeat(MAX_OAUTH_BUNDLE_CHARS + 16),
            ..test_bundle()
        };
        let err = oauth_token_set_with(&kc, "p_ab12cd34", OAuthStorageMode::Single, &huge)
            .expect_err("超上限必须拒写");
        assert!(err.contains("超上限"), "{err}");
        assert!(
            !err.contains(&"a".repeat(64)),
            "错误消息零 token 片段: {err}"
        );
        assert_eq!(
            oauth_token_get_with(&kc, "p_ab12cd34", OAuthStorageMode::Single).unwrap(),
            Some(old)
        );
    }

    /// 损坏 JSON / 非法包读出即拒:两种模式都不得把损坏值当「未登录」。
    #[test]
    fn oauth_damaged_bundle_fails_closed() {
        for mode in [OAuthStorageMode::Single, OAuthStorageMode::Generation] {
            let kc = FakeOAuthKeychain::new();
            kc.map
                .borrow_mut()
                .insert(oauth_account("p_ab12cd34"), "not json".to_string());
            assert!(
                oauth_token_get_with(&kc, "p_ab12cd34", mode).is_err(),
                "{mode:?}"
            );
        }
        // JSON 合法但包非法(空 access_token)→ 也拒。
        let kc = FakeOAuthKeychain::new();
        kc.map.borrow_mut().insert(
            oauth_account("p_ab12cd34"),
            r#"{"access_token":"","refresh_token":"r","expires_at":1,"device_id":"d"}"#.to_string(),
        );
        assert!(oauth_token_get_with(&kc, "p_ab12cd34", OAuthStorageMode::Single).is_err());
    }

    /// 隐私硬约束「错误消息零 token 片段」(2026-10-17 review M-1):
    /// serde 类型不匹配错误会把冒犯值原样打进消息 —— 存储条目是 JSON
    /// 字符串形态(整包 token 被存成串)时,旧实现会把 token 本体带进
    /// Err。解析错误一律固定哨兵,绝不回显条目内容。
    #[test]
    fn oauth_parse_errors_are_fixed_sentinels_without_entry_content() {
        const TOKEN_SECRET: &str = "TOKEN-BODY-SECRET-abc123";
        const MANIFEST_SECRET: &str = "MANIFEST-BODY-SECRET-xyz789";
        // 单条目模式:条目内容 = JSON 字符串(冒犯值会被 serde 打进消息)。
        let kc = FakeOAuthKeychain::new();
        kc.map
            .borrow_mut()
            .insert(oauth_account("p_ab12cd34"), format!("\"{TOKEN_SECRET}\""));
        let err = oauth_token_get_with(&kc, "p_ab12cd34", OAuthStorageMode::Single)
            .expect_err("JSON 字符串不是合法 token 包,必须拒");
        assert_eq!(err, "oauth token 包解析失败", "错误必须是固定哨兵");
        assert!(!err.contains(TOKEN_SECRET), "错误不得回显条目内容: {err}");
        // 分代模式:manifest 条目内容同样不得回显。
        let kc = FakeOAuthKeychain::new();
        let leaky_manifest = format!("\"{MANIFEST_SECRET}\"");
        kc.map
            .borrow_mut()
            .insert(oauth_account("p_ab12cd34"), leaky_manifest.clone());
        let err = oauth_token_get_with(&kc, "p_ab12cd34", OAuthStorageMode::Generation)
            .expect_err("JSON 字符串不是合法 manifest,必须拒");
        assert_eq!(err, "oauth manifest 解析失败", "错误必须是固定哨兵");
        assert!(
            !err.contains(MANIFEST_SECRET),
            "错误不得回显条目内容: {err}"
        );
        // 直接锁 parse_oauth_manifest 的错误串。
        let err = parse_oauth_manifest(&leaky_manifest).unwrap_err();
        assert_eq!(err, "oauth manifest 解析失败");
        assert!(!err.contains(MANIFEST_SECRET));
    }

    /// 连续写入:代号 +1、相邻两代落不同槽位;提交后旧代分片被清,
    /// 新代完整可读(槽位复用不留无限垃圾)。
    #[test]
    fn oauth_windows_generation_advances_and_cleans_old_slot() {
        let kc = FakeOAuthKeychain::new();
        let base = oauth_account("p_ab12cd34");
        oauth_token_set_with(
            &kc,
            "p_ab12cd34",
            OAuthStorageMode::Generation,
            &test_bundle(),
        )
        .unwrap();
        assert_eq!(
            parse_oauth_manifest(&kc.map.borrow()[&base]).unwrap().gen,
            1
        );
        let second = OAuthTokenBundle {
            access_token: "second-access".to_string(),
            ..test_bundle()
        };
        oauth_token_set_with(&kc, "p_ab12cd34", OAuthStorageMode::Generation, &second).unwrap();
        assert_eq!(
            parse_oauth_manifest(&kc.map.borrow()[&base]).unwrap().gen,
            2
        );
        // gen1 槽 = 1%2 = 1(旧代,已清);gen2 槽 = 0(当前)。
        assert_eq!(kc.accounts(), vec![base.clone(), format!("{base}.g0.0")]);
    }

    /// 删除(退出登录)= 两槽 × 分片上界全量清扫:manifest 损坏 / 历史
    /// 残留垃圾也不留不可达 token 分片。
    #[test]
    fn oauth_windows_delete_sweeps_all_slots() {
        let kc = FakeOAuthKeychain::new();
        let base = oauth_account("p_ab12cd34");
        oauth_token_set_with(
            &kc,
            "p_ab12cd34",
            OAuthStorageMode::Generation,
            &test_bundle(),
        )
        .unwrap();
        // 注入不可达垃圾分片(模拟历史清理失败残留)。
        kc.map
            .borrow_mut()
            .insert(format!("{base}.g0.9"), "garbage".to_string());
        oauth_token_delete_with(&kc, "p_ab12cd34", OAuthStorageMode::Generation).unwrap();
        assert!(kc.map.borrow().is_empty(), "删除后不得残留任何条目");
        // manifest 损坏时删除同样扫干净。
        let kc = FakeOAuthKeychain::new();
        kc.map
            .borrow_mut()
            .insert(base.clone(), "not json".to_string());
        kc.map
            .borrow_mut()
            .insert(format!("{base}.g1.0"), "garbage".to_string());
        oauth_token_delete_with(&kc, "p_ab12cd34", OAuthStorageMode::Generation).unwrap();
        assert!(kc.map.borrow().is_empty());
    }

    // ─── 2026-10-21 统一条目(vault)─────────────────────────────────────

    /// vault 键族判定:per-entry BYOK key(全局族)/ OAuth 逻辑键 /
    /// variant 域前缀键三族放行;其余(裸白名单键、垃圾字段)不入 vault。
    #[test]
    fn is_vault_key_accepts_three_families_only() {
        assert!(is_vault_key("llm_api_key_p_ab12cd34"));
        assert!(is_vault_key("llm_oauth_p_ab12cd34"));
        assert!(is_vault_key("authv:cn:refresh_token"));
        assert!(is_vault_key("authv:intl_dev:search_api_key_tavily"));
        // 裸白名单键在 vault 里必须带 variant 前缀,裸形态是旧 blob 的
        // 字段,不是 vault 键。
        assert!(!is_vault_key("search_api_key_tavily"));
        assert!(!is_vault_key("llm_api_key")); // 裸旧 key 同理
        assert!(!is_vault_key("refresh_token"));
        assert!(!is_vault_key("secrets"));
        assert!(!is_vault_key("unknown_junk"));
    }

    /// vault 解析:三族键保留,杂字段丢弃,坏 JSON / 非 string 值报错
    /// (与 parse_blob 同口径)。
    #[test]
    fn real_delete_and_migration_timeout_preserve_all_sources() {
        let _g = blob_lock();
        for operation in ["delete", "migration_empty", "migration_fold", "auth_clear"] {
            reset_all_variant_migration_state();
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("locks");
            let mut fake = FakeSecretsBackend::new();
            fake.lock_root = Some(root.clone());
            let be = Arc::new(fake);
            be.insert(
                byok_keychain_service(),
                VAULT_ACCOUNT,
                r#"{"__kaya_vault_schema":"1","llm_api_key_p":"keep"}"#,
            );
            let variant = keychain_service(Region::Cn, false);
            be.insert(variant, LEGACY_AUTH_ACCESS_ACCOUNT, "legacy-access");
            be.insert(variant, "search_api_key_tavily", "legacy-key");
            if operation == "migration_empty" {
                be.map
                    .lock()
                    .unwrap()
                    .remove(&(variant.into(), "search_api_key_tavily".into()));
            }
            if operation == "migration_fold" {
                be.insert(variant, LEGACY_AUTH_REFRESH_ACCOUNT, "legacy-refresh");
            }
            let before = be.map.lock().unwrap().clone();
            let held =
                acquire_vault_file_lock(&root, &vault_lock_identity(), std::time::Duration::ZERO)
                    .unwrap();
            let result = match operation {
                "delete" => secret_delete_with(
                    be.as_ref(),
                    BlobLayout::Unified,
                    Region::Cn,
                    false,
                    "search_api_key_tavily",
                ),
                "auth_clear" => {
                    auth_token_clear_with(be.as_ref(), BlobLayout::Unified, Region::Cn, false)
                }
                _ => ensure_unified_migration_with(be.as_ref(), Region::Cn, false),
            };
            drop(held);
            assert_eq!(
                result.unwrap_err(),
                "keychain_vault_lock_timeout",
                "{operation}"
            );
            assert_eq!(be.set_calls.load(Ordering::Relaxed), 0, "{operation}");
            assert_eq!(be.delete_calls.load(Ordering::Relaxed), 0, "{operation}");
            assert_eq!(*be.map.lock().unwrap(), before, "{operation}");
        }
    }

    #[test]
    fn dev_profile_vault_locks_are_independent_but_same_namespace_excludes() {
        let dir = tempfile::tempdir().unwrap();
        let a = vault_lock_identity_for(Some("aaaaaaaaaaaa"), true);
        let b = vault_lock_identity_for(Some("bbbbbbbbbbbb"), true);
        let prod = vault_lock_identity_for(None, false);
        assert_ne!(a, b);
        assert_ne!(a, prod);
        let _held_a = acquire_vault_file_lock(dir.path(), &a, std::time::Duration::ZERO).unwrap();
        let _held_b = acquire_vault_file_lock(dir.path(), &b, std::time::Duration::ZERO).unwrap();
        let _held_prod =
            acquire_vault_file_lock(dir.path(), &prod, std::time::Duration::ZERO).unwrap();
        assert_eq!(
            acquire_vault_file_lock(dir.path(), &a, std::time::Duration::ZERO).unwrap_err(),
            "keychain_vault_lock_timeout"
        );
    }

    #[test]
    fn real_delete_and_migration_wait_for_upgrade_without_clearing_legacy() {
        let _g = blob_lock();
        for operation in ["delete", "migration_empty", "migration_fold"] {
            reset_all_variant_migration_state();
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("locks");
            let mut fake = FakeSecretsBackend::new();
            fake.lock_root = Some(root.clone());
            let (tx, rx) = std::sync::mpsc::channel();
            *fake.lock_attempt.lock().unwrap() = Some(tx);
            let be = Arc::new(fake);
            let variant = keychain_service(Region::Cn, false);
            be.insert(variant, LEGACY_AUTH_ACCESS_ACCOUNT, "legacy-access");
            if operation != "migration_empty" {
                be.insert(variant, "search_api_key_tavily", "legacy-key");
            }
            if operation == "migration_fold" {
                be.insert(variant, LEGACY_AUTH_REFRESH_ACCOUNT, "legacy-refresh");
            }
            be.insert(
                byok_keychain_service(),
                VAULT_ACCOUNT,
                r#"{"__kaya_vault_schema":"1","llm_api_key_p":"keep"}"#,
            );
            let held =
                acquire_vault_file_lock(&root, &vault_lock_identity(), std::time::Duration::ZERO)
                    .unwrap();
            let worker = be.clone();
            let thread = std::thread::spawn(move || {
                if operation == "delete" {
                    secret_delete_with(
                        worker.as_ref(),
                        BlobLayout::Unified,
                        Region::Cn,
                        false,
                        "search_api_key_tavily",
                    )
                } else {
                    ensure_unified_migration_with(worker.as_ref(), Region::Cn, false)
                }
            });
            rx.recv().unwrap();
            // 升级发生于旧事务请求锁之后、取得锁之前；所有旧源必须仍原样。
            be.insert(
                byok_keychain_service(),
                VAULT_ACCOUNT,
                r#"{"__kaya_vault_schema":"99","llm_api_key_p":"new"}"#,
            );
            let expected = be.map.lock().unwrap().clone();
            drop(held);
            assert_eq!(
                thread.join().unwrap().unwrap_err(),
                VAULT_SCHEMA_UNSUPPORTED,
                "{operation}"
            );
            assert_eq!(be.set_calls.load(Ordering::Relaxed), 0, "{operation}");
            assert_eq!(be.delete_calls.load(Ordering::Relaxed), 0, "{operation}");
            assert_eq!(*be.map.lock().unwrap(), expected, "{operation}");
        }
    }

    #[test]
    fn oauth_legacy_cleanup_timeout_has_zero_writes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("locks");
        let mut fake = FakeSecretsBackend::new();
        fake.lock_root = Some(root.clone());
        let be = Arc::new(fake);
        be.insert(byok_keychain_service(), "llm_oauth_p", "legacy-bundle");
        let oauth = VaultOAuthKeychain {
            be: be.clone(),
            service: byok_keychain_service(),
            region: Region::Cn,
            staging: false,
        };
        let _held =
            acquire_vault_file_lock(&root, &vault_lock_identity(), std::time::Duration::ZERO)
                .unwrap();
        for result in [
            oauth.get("llm_oauth_p").map(|_| ()),
            oauth.set("llm_oauth_p", "new"),
            oauth.delete("llm_oauth_p"),
        ] {
            assert_eq!(result.unwrap_err(), "keychain_vault_lock_timeout");
        }
        assert_eq!(be.set_calls.load(Ordering::Relaxed), 0);
        assert_eq!(be.delete_calls.load(Ordering::Relaxed), 0);
        assert_eq!(
            be.get(byok_keychain_service(), "llm_oauth_p")
                .unwrap()
                .as_deref(),
            Some("legacy-bundle")
        );
    }

    #[test]
    fn all_legacy_cleanup_stays_under_same_transaction_guard() {
        let dir = tempfile::tempdir().unwrap();
        let mut fake = FakeSecretsBackend::new();
        fake.lock_root = Some(dir.path().join("locks"));
        let be = Arc::new(fake);
        {
            let _g = blob_lock();
            reset_all_variant_migration_state();
            let variant = keychain_service(Region::Cn, false);
            be.insert(variant, "search_api_key_tavily", "legacy-key");
            be.insert(variant, LEGACY_AUTH_REFRESH_ACCOUNT, "legacy-refresh");
            be.insert(variant, LEGACY_AUTH_ACCESS_ACCOUNT, "legacy-access");
            // fake每次set/delete都用第二fd验证namespace仍被锁,覆盖折叠后cleanup。
            secret_delete_with(
                be.as_ref(),
                BlobLayout::Unified,
                Region::Cn,
                false,
                "search_api_key_tavily",
            )
            .unwrap();
            secret_set_with(
                be.as_ref(),
                BlobLayout::Unified,
                Region::Cn,
                false,
                PROXY_PASSWORD_KEY,
                "proxy",
            )
            .unwrap();
            secret_delete_with(
                be.as_ref(),
                BlobLayout::Unified,
                Region::Cn,
                false,
                PROXY_PASSWORD_KEY,
            )
            .unwrap();
            auth_token_store_with(be.as_ref(), BlobLayout::Unified, Region::Cn, false, "auth")
                .unwrap();
            assert!(auth_token_clear_if_matches_with(
                be.as_ref(),
                BlobLayout::Unified,
                Region::Cn,
                false,
                "auth"
            )
            .unwrap());
            auth_token_clear_with(be.as_ref(), BlobLayout::Unified, Region::Cn, false).unwrap();
        }
        let oauth = VaultOAuthKeychain {
            be: be.clone(),
            service: byok_keychain_service(),
            region: Region::Cn,
            staging: false,
        };
        be.insert(byok_keychain_service(), "llm_oauth_p", "legacy-bundle");
        assert_eq!(
            oauth.get("llm_oauth_p").unwrap().as_deref(),
            Some("legacy-bundle")
        );
        oauth.set("llm_oauth_p", "new").unwrap();
        oauth.delete("llm_oauth_p").unwrap();
        assert!(be.delete_calls.load(Ordering::Relaxed) > 0);
    }

    #[test]
    fn vault_lock_child() {
        let Some(root) = std::env::var_os("KAYA_TEST_VAULT_LOCK_ROOT") else {
            return;
        };
        let mode = std::env::var("KAYA_TEST_VAULT_LOCK_MODE").unwrap();
        let result = acquire_vault_file_lock(
            std::path::Path::new(&root),
            "test",
            std::time::Duration::from_millis(30),
        );
        if mode == "blocked" {
            assert_eq!(result.unwrap_err(), "keychain_vault_lock_timeout");
        } else {
            let _lock = result.unwrap();
            std::process::exit(0);
        }
    }

    #[test]
    fn vault_file_lock_excludes_process_and_exit_releases_inode() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("locks");
        let held = acquire_vault_file_lock(&root, "test", std::time::Duration::ZERO).unwrap();
        let run = |mode: &str| {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "secret_tauri::tests::vault_lock_child",
                    "--nocapture",
                ])
                .env("KAYA_TEST_VAULT_LOCK_ROOT", &root)
                .env("KAYA_TEST_VAULT_LOCK_MODE", mode)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
        };
        assert!(run("blocked").success());
        drop(held);
        assert!(run("exit").success());
        let _again = acquire_vault_file_lock(&root, "test", std::time::Duration::ZERO).unwrap();
        assert_eq!(
            std::fs::read_dir(&root).unwrap().count(),
            1,
            "持久inode不删除重建"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
                0o700
            );
            let file = std::fs::read_dir(&root)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            assert_eq!(
                std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn vault_lock_timeout_zero_writes_and_upgrade_precedes_waiting_writer_read() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("locks");
        let mut be = FakeSecretsBackend::new();
        be.lock_root = Some(root.clone());
        let be = std::sync::Arc::new(be);
        let identity = vault_lock_identity();
        let held = acquire_vault_file_lock(&root, &identity, std::time::Duration::ZERO).unwrap();
        let result = vault_rmw_verified_core(
            be.as_ref(),
            || read_vault_raw(be.as_ref()),
            |m| {
                m.insert("llm_api_key_p".into(), "old".into());
            },
            |_| true,
        );
        assert_eq!(result.unwrap_err(), "keychain_vault_lock_timeout");
        assert_eq!(be.set_calls.load(Ordering::Relaxed), 0);
        let writer = be.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            tx.send(()).unwrap();
            vault_rmw_verified_core(
                writer.as_ref(),
                || read_vault_raw(writer.as_ref()),
                |m| {
                    m.insert("llm_api_key_p".into(), "old".into());
                },
                |_| true,
            )
        });
        rx.recv().unwrap();
        // 升级writer在持锁范围内发布新版;等待中的旧writer只能读到新版并拒写。
        be.insert(
            byok_keychain_service(),
            VAULT_ACCOUNT,
            r#"{"__kaya_vault_schema":"99","llm_api_key_p":"new"}"#,
        );
        drop(held);
        assert_eq!(
            thread.join().unwrap().unwrap_err(),
            VAULT_SCHEMA_UNSUPPORTED
        );
        assert_eq!(be.set_calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn vault_version_metadata_keeps_shipped_flat_map_compatibility() {
        let be = FakeSecretsBackend::new();
        let raw = r#"{"llm_api_key_p":"known","junk":"drop"}"#;
        let map = parse_vault(raw).unwrap();
        assert_eq!(map.len(), 1);
        write_vault_with(&be, &map).unwrap();
        let raw = be
            .get(byok_keychain_service(), VAULT_ACCOUNT)
            .unwrap()
            .unwrap();
        let old_parser: HashMap<String, String> = serde_json::from_str(&raw).unwrap();
        assert_eq!(old_parser["llm_api_key_p"], "known");
        let parsed = parse_vault(&raw).unwrap();
        assert_eq!(parsed, map);
        assert!(!parsed.contains_key(VAULT_SCHEMA_KEY));
    }

    #[test]
    fn future_vault_schema_blocks_all_writes() {
        let _guard = blob_lock();
        for schema in [r#""99""#, "99", "null"] {
            reset_all_variant_migration_state();
            let be = FakeSecretsBackend::new();
            let raw = format!(r#"{{"__kaya_vault_schema":{schema},"llm_api_key_p":"keep"}}"#);
            be.insert(byok_keychain_service(), VAULT_ACCOUNT, &raw);
            assert!(read_vault_raw(&be).is_err());
            assert!(
                auth_token_store_with(&be, BlobLayout::Unified, Region::Cn, false, "new-auth")
                    .is_err()
            );
            assert!(secret_set_with(
                &be,
                BlobLayout::Unified,
                Region::Cn,
                false,
                "llm_api_key_p",
                "new"
            )
            .is_err());
            assert!(secret_delete_with(
                &be,
                BlobLayout::Unified,
                Region::Cn,
                false,
                "llm_api_key_p"
            )
            .is_err());
            assert!(vault_rmw_verified_core(
                &be,
                || read_vault_raw(&be),
                |m| {
                    m.insert("llm_api_key_q".into(), "new".into());
                },
                |_| true
            )
            .is_err());
            assert_eq!(be.set_calls.load(Ordering::Relaxed), 0);
            assert_eq!(be.delete_calls.load(Ordering::Relaxed), 0);
            assert_eq!(
                be.get(byok_keychain_service(), VAULT_ACCOUNT)
                    .unwrap()
                    .as_deref(),
                Some(raw.as_str())
            );
        }
    }

    #[test]
    fn parse_vault_keeps_families_and_rejects_corrupt() {
        let raw = r#"{"llm_api_key_p_ab12cd34":"sk-1","authv:cn:refresh_token":"rt","llm_oauth_p_ab12cd34":"{}","refresh_token":"x","junk":"y"}"#;
        let map = parse_vault(raw).unwrap();
        assert_eq!(map.len(), 3);
        assert_eq!(
            map.get("authv:cn:refresh_token").map(String::as_str),
            Some("rt")
        );
        assert!(!map.contains_key("refresh_token"));
        assert!(!map.contains_key("junk"));
        assert!(parse_vault("not json").is_err());
        assert!(parse_vault(r#"{"authv:cn:refresh_token":1}"#).is_err());
    }

    /// 逻辑键 → vault 存储键:profile key 原样(全局族);其余白名单键与
    /// auth 的 refresh_token 归本 variant 前缀,四 variant 互不相同。
    #[test]
    fn vault_storage_key_routes_shared_credentials_and_rest_per_variant() {
        assert_eq!(
            vault_storage_key(Region::Cn, false, "llm_api_key_p_ab12cd34"),
            "llm_api_key_p_ab12cd34"
        );
        for key in [
            PROXY_PASSWORD_KEY,
            PROXY_HTTP_PASSWORD_KEY,
            PROXY_HTTPS_PASSWORD_KEY,
            PROXY_SOCKS5_PASSWORD_KEY,
        ] {
            for region in [Region::Cn, Region::Intl] {
                for staging in [false, true] {
                    assert_eq!(vault_storage_key(region, staging, key), key);
                    assert_eq!(
                        service_for_key(key, region, staging),
                        byok_keychain_service()
                    );
                    assert!(is_vault_key(key));
                }
            }
        }
        assert_eq!(
            vault_storage_key(Region::Cn, false, "refresh_token"),
            "authv:cn:refresh_token"
        );
        assert_eq!(
            vault_storage_key(Region::Cn, true, "search_api_key_tavily"),
            "authv:cn_dev:search_api_key_tavily"
        );
        assert_eq!(
            vault_storage_key(Region::Intl, false, "channel_wecom_secret"),
            "authv:intl:channel_wecom_secret"
        );
        assert_eq!(
            vault_storage_key(Region::Intl, true, "llm_api_key"),
            "authv:intl_dev:llm_api_key"
        );
    }

    /// auth_region 的 variant tag 与 keychain_service 四值一一对应。
    #[test]
    fn keychain_variant_tag_matches_service_quadrant() {
        use crate::auth_region::keychain_variant_tag;
        assert_eq!(keychain_variant_tag(Region::Cn, false), "cn");
        assert_eq!(keychain_variant_tag(Region::Cn, true), "cn_dev");
        assert_eq!(keychain_variant_tag(Region::Intl, false), "intl");
        assert_eq!(keychain_variant_tag(Region::Intl, true), "intl_dev");
    }

    #[test]
    fn dev_profile_service_isolated_only_for_valid_debug_dev_profiles() {
        for service in [
            "com.kaya.byok",
            "com.kaya.dev.auth",
            "com.kaya.intl.dev.auth",
            "com.kaya.auth",
        ] {
            assert_eq!(dev_profile_service_for(service, None, true), service);
            assert_eq!(
                dev_profile_service_for(service, Some("abcdef123456"), false),
                service
            );
        }
        assert_eq!(
            dev_profile_service_for("com.kaya.byok", Some("abcdef123456"), true),
            "com.kaya.byok.dev.abcdef123456"
        );
        assert_eq!(
            dev_profile_service_for("com.kaya.dev.auth", Some("abcdef123456"), true),
            "com.kaya.dev.auth.abcdef123456"
        );
        assert_eq!(
            dev_profile_service_for("com.kaya.intl.dev.auth", Some("abcdef123456"), true),
            "com.kaya.intl.dev.auth.abcdef123456"
        );
        assert_eq!(
            dev_profile_service_for("com.kaya.auth", Some("abcdef123456"), true),
            "com.kaya.auth"
        );
        for invalid in ["ABCDEF123456", "short", "abcdef12345/", "abcdef1234567"] {
            assert_eq!(
                dev_profile_service_for("com.kaya.byok", Some(invalid), true),
                "com.kaya.byok"
            );
        }
        assert_ne!(
            dev_profile_service_for("com.kaya.byok", Some("abcdef123456"), true),
            dev_profile_service_for("com.kaya.byok", Some("123456abcdef"), true)
        );
    }

    /// 布局判定:本 host(macOS/Linux)恒 Unified;Legacy 分支由显式参数
    /// 覆盖(同 OAuthStorageMode 测试模式)。
    #[test]
    fn blob_layout_is_unified_off_windows() {
        if cfg!(windows) {
            assert_eq!(blob_layout(), BlobLayout::Legacy);
        } else {
            assert_eq!(blob_layout(), BlobLayout::Unified);
        }
    }

    /// Unified 布局:get 按 vault 存储键取值(profile 全局族 / 其余
    /// variant 族);未配置 = Ok(None)。
    #[test]
    fn unified_secret_get_reads_storage_key_from_vault() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Cn, false);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        be.insert(
            byok_keychain_service(),
            "vault",
            r#"{"llm_api_key_p_ab12cd34":"sk-1","authv:cn:search_api_key_tavily":"tv-1"}"#,
        );
        assert_eq!(
            secret_get_with(
                &be,
                BlobLayout::Unified,
                Region::Cn,
                false,
                "llm_api_key_p_ab12cd34"
            )
            .unwrap()
            .as_deref(),
            Some("sk-1")
        );
        assert_eq!(
            secret_get_with(
                &be,
                BlobLayout::Unified,
                Region::Cn,
                false,
                "search_api_key_tavily"
            )
            .unwrap()
            .as_deref(),
            Some("tv-1")
        );
        // 别的 variant 读不到本 variant 的键(字段级隔离)。
        assert_eq!(
            secret_get_with(
                &be,
                BlobLayout::Unified,
                Region::Intl,
                false,
                "search_api_key_tavily"
            )
            .unwrap(),
            None
        );
        assert_eq!(
            secret_get_with(
                &be,
                BlobLayout::Unified,
                Region::Cn,
                false,
                "channel_wecom_secret"
            )
            .unwrap(),
            None
        );
    }

    /// Unified 布局:set 写 vault 存储键;delete 移除后 vault 空则条目
    /// 删除;profile key 与其余键互不串扰。
    #[test]
    fn unified_secret_set_and_delete_roundtrip() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Cn, true);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        secret_set_with(
            &be,
            BlobLayout::Unified,
            Region::Cn,
            true,
            "llm_api_key_p_1",
            "sk",
        )
        .unwrap();
        secret_set_with(
            &be,
            BlobLayout::Unified,
            Region::Cn,
            true,
            "search_api_key_tavily",
            "tv",
        )
        .unwrap();
        let vault =
            parse_vault(&be.get(byok_keychain_service(), "vault").unwrap().unwrap()).unwrap();
        assert_eq!(vault.len(), 2);
        assert!(vault.contains_key("llm_api_key_p_1"));
        assert!(vault.contains_key("authv:cn_dev:search_api_key_tavily"));

        secret_delete_with(
            &be,
            BlobLayout::Unified,
            Region::Cn,
            true,
            "search_api_key_tavily",
        )
        .unwrap();
        assert!(be.has(byok_keychain_service(), "vault"), "还有键,条目保留");
        secret_delete_with(
            &be,
            BlobLayout::Unified,
            Region::Cn,
            true,
            "llm_api_key_p_1",
        )
        .unwrap();
        assert!(!be.has(byok_keychain_service(), "vault"), "空 vault 删条目");
    }

    /// Unified 布局下 set/get 会顺带完成旧域迁移(get 路径即触发)。
    #[test]
    fn unified_secret_get_triggers_lazy_migration() {
        let _g = blob_lock();
        let tag = crate::auth_region::keychain_variant_tag(Region::Intl, false);
        reset_unified_migration_clear_for_test(tag);
        let be = FakeSecretsBackend::new();
        be.insert(
            keychain_service(Region::Intl, false),
            "secrets",
            r#"{"search_api_key_tavily":"tv-old"}"#,
        );
        assert_eq!(
            secret_get_with(
                &be,
                BlobLayout::Unified,
                Region::Intl,
                false,
                "search_api_key_tavily"
            )
            .unwrap()
            .as_deref(),
            Some("tv-old")
        );
        assert!(be.has(byok_keychain_service(), "vault"));
        assert!(!be.has(keychain_service(Region::Intl, false), "secrets"));
    }

    /// IPC 形状闸天然拒收 vault 内部键族(冒号 / llm_oauth_ 前缀)——
    /// 前端永远无法经通用命令读写 vault 的 auth / OAuth 字段。
    #[test]
    fn validate_secret_key_rejects_vault_internal_keys() {
        assert!(validate_secret_key("authv:cn:refresh_token").is_err());
        assert!(validate_secret_key("llm_oauth_p_ab12cd34").is_err());
        assert!(validate_secret_key("vault").is_err());
    }

    /// 2026-10-22 #124:`authv:` 族收紧为「合法 tag + 白名单 / refresh
    /// 后缀」—— 现有合法键必须全过(否则升级即丢 secret),垃圾字段拒收。
    #[test]
    fn variant_vault_key_shape_accepts_legal_and_rejects_junk() {
        // 合法:四个 tag × 白名单键 + refresh_token。
        for tag in VARIANT_TAGS {
            for key in ALLOWED_SECRET_KEYS.iter().copied().chain(["refresh_token"]) {
                let full = format!("authv:{tag}:{key}");
                assert!(is_vault_key(&full), "合法 variant 键必须保留:{full}");
            }
        }
        // 与本文件写入路径同源核对:白名单键 + refresh_token 之外没有合法后缀。
        for junk in [
            "authv:cn:junk",
            "authv:junk:refresh_token",
            "authv:cn:search_api_key_bing",
            "authv:cn:access_token",
            "authv:cn:",
            "authv:cn",
            "authv::refresh_token",
            "authv:CN:refresh_token",
            "authv:cn:refresh_token:extra",
            "authv:cn:llm_api_key_m_ab12cd34",
        ] {
            assert!(!is_vault_key(junk), "垃圾 variant 键必须滤除:{junk}");
        }
        // 另两族不受影响(profile 键原样、OAuth 逻辑键前缀族)。
        assert!(is_vault_key("llm_api_key_m_ab12cd34"));
        assert!(is_vault_key("llm_oauth_p_ab12cd34"));
        assert!(!is_vault_key("llm_api_key"));
    }

    /// 2026-10-22 #124:variant 标签表必须覆盖 `keychain_variant_tag` 的
    /// 全部四值 —— 加第五个 variant 时忘同步会红(而不是静默丢 secret)。
    #[test]
    fn variant_tag_table_covers_every_region_and_staging() {
        for region in [Region::Cn, Region::Intl] {
            for staging in [false, true] {
                let tag = crate::auth_region::keychain_variant_tag(region, staging);
                assert!(
                    VARIANT_TAGS.contains(&tag),
                    "VARIANT_TAGS 缺 {tag}({region:?} / staging={staging})"
                );
            }
        }
    }

    /// VaultOAuthKeychain:vault 命中直接返回,不读旧独立条目。
    ///
    /// ⚠️ 本组测试**不持 `blob_lock`**(方法内部自取,std Mutex 不可重入,
    /// 测试持锁再调方法会自死锁);共享全局态只有 UNIFIED_MIGRATION_CLEAR
    /// 标记 —— 用 fail_get 让一个白名单 per-key 读失败(source_unreadable),
    /// 使 ensure_unified_migration_with 不置净空标记;同时**不 reset 该
    /// 标记**(锁外 reset 会撞击同 tag 持锁测试的「置位 → 断言」窗口,
    /// 2026-10-22 复审 Important #1)—— 本组测试对标记状态不敏感:标记
    /// 未置位时 ensure 的五源折叠对本组 fake 是 no-op,已置位时 ensure
    /// 仅早退 Ok(()),legacy `llm_oauth_*` 条目走 VaultOAuthKeychain 自身
    /// 惰性迁移,两种路径行为一致。
    #[test]
    fn vault_oauth_get_hits_vault_without_legacy_probe() {
        let be = std::sync::Arc::new(FakeSecretsBackend::new());
        be.fail_get("channel_wecom_secret");
        be.insert(
            byok_keychain_service(),
            "vault",
            r#"{"llm_oauth_p_ab12cd34":"bundle-json"}"#,
        );
        let kc = VaultOAuthKeychain {
            be: be.clone(),
            service: byok_keychain_service(),
            region: Region::Cn,
            staging: false,
        };
        assert_eq!(
            kc.get("llm_oauth_p_ab12cd34").unwrap().as_deref(),
            Some("bundle-json")
        );
        assert!(!be.has(byok_keychain_service(), "llm_oauth_p_ab12cd34"));
    }

    /// VaultOAuthKeychain:vault 未命中 → 读旧独立条目 → 折叠进 vault →
    /// 删旧(2026-10-07 profile key 迁移同型);折叠后旧条目不存在。
    #[test]
    fn vault_oauth_get_lazily_migrates_legacy_item() {
        let be = std::sync::Arc::new(FakeSecretsBackend::new());
        be.fail_get("channel_wecom_secret");
        be.insert(
            byok_keychain_service(),
            "llm_oauth_p_ab12cd34",
            "bundle-json",
        );
        let kc = VaultOAuthKeychain {
            be: be.clone(),
            service: byok_keychain_service(),
            region: Region::Cn,
            staging: true,
        };
        assert_eq!(
            kc.get("llm_oauth_p_ab12cd34").unwrap().as_deref(),
            Some("bundle-json")
        );
        assert!(
            !be.has(byok_keychain_service(), "llm_oauth_p_ab12cd34"),
            "旧条目已删"
        );
        let vault =
            parse_vault(&be.get(byok_keychain_service(), "vault").unwrap().unwrap()).unwrap();
        assert_eq!(
            vault.get("llm_oauth_p_ab12cd34").map(String::as_str),
            Some("bundle-json")
        );
        // 双未命中 = Ok(None)。
        assert_eq!(kc.get("llm_oauth_p_ffffffff").unwrap(), None);
    }

    /// VaultOAuthKeychain:set 写 vault 并 best-effort 清旧位;delete 两侧
    /// 都清(幂等)。
    #[test]
    fn vault_oauth_set_and_delete_manage_both_places() {
        let be = std::sync::Arc::new(FakeSecretsBackend::new());
        be.fail_get("channel_wecom_secret");
        be.insert(byok_keychain_service(), "llm_oauth_p_ab12cd34", "old");
        let kc = VaultOAuthKeychain {
            be: be.clone(),
            service: byok_keychain_service(),
            region: Region::Intl,
            staging: false,
        };
        kc.set("llm_oauth_p_ab12cd34", "new").unwrap();
        assert!(!be.has(byok_keychain_service(), "llm_oauth_p_ab12cd34"));
        let vault =
            parse_vault(&be.get(byok_keychain_service(), "vault").unwrap().unwrap()).unwrap();
        assert_eq!(
            vault.get("llm_oauth_p_ab12cd34").map(String::as_str),
            Some("new")
        );
        kc.delete("llm_oauth_p_ab12cd34").unwrap();
        // 空 map = 删条目(write_vault_with 语义),vault 可能整体不存在。
        let vault = be
            .get(byok_keychain_service(), "vault")
            .unwrap()
            .map(|raw| parse_vault(&raw).unwrap())
            .unwrap_or_default();
        assert!(!vault.contains_key("llm_oauth_p_ab12cd34"));
    }

    /// 回归(2026-10-22 终审 M2):OAuth get 惰性迁移与对端整 item 写
    /// 竞争 —— ① 对端陈旧写覆盖折叠结果时 read-back 重试收敛,双方键
    /// 并存、legacy 旧条目照删;② 重试耗尽时 RMW Err → **不删** legacy、
    /// 已读值照常返回(不丢 token),锁「Err 分支不继续删 legacy」接线。
    #[test]
    fn vault_oauth_get_migration_survives_concurrent_clobber() {
        let be = std::sync::Arc::new(FakeSecretsBackend::new());
        be.fail_get("channel_wecom_secret");
        be.insert(
            byok_keychain_service(),
            "llm_oauth_p_ab12cd34",
            "bundle-json",
        );
        be.clobber_vault_after_set(r#"{"authv:cn:refresh_token":"rt-other"}"#, 1);
        let kc = VaultOAuthKeychain {
            be: be.clone(),
            service: byok_keychain_service(),
            region: Region::Intl,
            staging: true,
        };
        assert_eq!(
            kc.get("llm_oauth_p_ab12cd34").unwrap().as_deref(),
            Some("bundle-json")
        );
        let vault =
            parse_vault(&be.get(byok_keychain_service(), "vault").unwrap().unwrap()).unwrap();
        assert_eq!(
            vault.get("llm_oauth_p_ab12cd34").map(String::as_str),
            Some("bundle-json"),
            "折叠键不得被并发整 item 写覆盖丢失"
        );
        assert_eq!(
            vault.get("authv:cn:refresh_token").map(String::as_str),
            Some("rt-other"),
            "对端字段也不得丢"
        );
        assert!(!be.has(byok_keychain_service(), "llm_oauth_p_ab12cd34"));

        // 重试耗尽(对端病态持续覆盖):Err → 不删 legacy、照常返回。
        let be2 = std::sync::Arc::new(FakeSecretsBackend::new());
        be2.fail_get("channel_wecom_secret");
        be2.insert(
            byok_keychain_service(),
            "llm_oauth_p_ab12cd34",
            "bundle-json",
        );
        be2.clobber_vault_after_set("{}", usize::MAX);
        let kc2 = VaultOAuthKeychain {
            be: be2.clone(),
            service: byok_keychain_service(),
            region: Region::Intl,
            staging: true,
        };
        assert_eq!(
            kc2.get("llm_oauth_p_ab12cd34").unwrap().as_deref(),
            Some("bundle-json"),
            "RMW 失败时已读值照常返回"
        );
        assert!(
            be2.has(byok_keychain_service(), "llm_oauth_p_ab12cd34"),
            "RMW 失败不得删 legacy 旧条目"
        );
    }

    #[test]
    fn oauth_token_set_and_delete_bump_secret_credential_version() {
        let kc = FakeOAuthKeychain::default();
        let bundle = OAuthTokenBundle {
            access_token: "at-ver-1".into(),
            refresh_token: "rt-ver-1".into(),
            expires_at: 2_000_000_000,
            account_id: None,
            device_id: "dev-ver-1".into(),
        };
        let v0 = secret_credential_version();
        oauth_token_set_with(&kc, "p_ab12cd34", OAuthStorageMode::Single, &bundle).unwrap();
        let v1 = secret_credential_version();
        assert!(
            v1 >= v0 + 2,
            "oauth_token_set_with 必须由 SecretCredentialVersionGuard 前后递增凭据版本: {v0} -> {v1}"
        );

        oauth_token_delete_with(&kc, "p_ab12cd34", OAuthStorageMode::Single).unwrap();
        let v2 = secret_credential_version();
        assert!(
            v2 >= v1 + 2,
            "oauth_token_delete_with 必须由 SecretCredentialVersionGuard 前后递增凭据版本: {v1} -> {v2}"
        );
    }

    // ─── Finding #11: CredentialVersionTicket 跨进程凭据版本票据回归测试 ──

    #[test]
    fn credential_version_ticket_is_clone_send_sync() {
        fn assert_bounds<T: Clone + Send + Sync>() {}
        assert_bounds::<CredentialVersionTicket>();
    }

    #[test]
    fn credential_version_ticket_invalidated_by_cross_process_gate_epoch_bump() {
        let dir = tempfile::tempdir().unwrap();
        let locks_dir = dir.path().join("vault-locks");

        let ticket = capture_credential_version_ticket_at(&locks_dir);
        assert!(ticket.is_current(), "刚捕获的凭据票据必须有效");
        assert!(
            locks_dir.join("credential.gate-epoch").is_file(),
            "跨进程代际控制文件必须落盘为 vault-locks/credential.gate-epoch"
        );

        bump_credential_gate_epoch_cross_process_at_for_test(&locks_dir).unwrap();
        assert!(
            ticket.in_process_version_unchanged(),
            "跨进程模拟不得改动进程内原子版本号"
        );
        assert!(
            !ticket.is_current(),
            "跨进程 credential.gate-epoch 递增必须立即使既有凭据票据失效"
        );

        let refreshed = capture_credential_version_ticket_at(&locks_dir);
        assert!(refreshed.is_current());
    }

    #[test]
    fn credential_version_ticket_invalidated_by_vault_rmw_mutation() {
        struct LockedMemSecrets {
            lock_root: std::path::PathBuf,
            items: Mutex<HashMap<(String, String), String>>,
        }
        impl SecretsBackend for LockedMemSecrets {
            fn vault_lock_root(&self) -> Result<Option<std::path::PathBuf>, String> {
                Ok(Some(self.lock_root.clone()))
            }
            fn get(&self, service: &str, account: &str) -> Result<Option<String>, String> {
                Ok(self
                    .items
                    .lock()
                    .unwrap()
                    .get(&(service.to_string(), account.to_string()))
                    .cloned())
            }
            fn set(&self, service: &str, account: &str, value: &str) -> Result<(), String> {
                self.items.lock().unwrap().insert(
                    (service.to_string(), account.to_string()),
                    value.to_string(),
                );
                Ok(())
            }
            fn delete(&self, service: &str, account: &str) -> Result<(), String> {
                self.items
                    .lock()
                    .unwrap()
                    .remove(&(service.to_string(), account.to_string()));
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let locks_dir = dir.path().join("vault-locks");
        let be = LockedMemSecrets {
            lock_root: locks_dir.clone(),
            items: Mutex::new(HashMap::new()),
        };

        let ticket = capture_credential_version_ticket_at(&locks_dir);
        assert!(ticket.is_current());

        // 模拟另一进程只观察 GateEpoch（独立 GateEpoch 句柄 + GateEpochTicket）。
        let peer_control_path = locks_dir.canonicalize().unwrap().join("credential");
        let peer_epoch =
            kaya_core::coordination::work_store::gate_epoch::GateEpoch::for_control_path(
                &peer_control_path,
            )
            .unwrap();
        let peer_ticket = {
            let guard = peer_epoch.lock_control().unwrap();
            peer_epoch.ticket(&guard).unwrap()
        };
        assert!(peer_ticket.is_current());

        {
            let _g = blob_lock();
            secret_set_with(
                &be,
                BlobLayout::Unified,
                Region::Cn,
                false,
                "llm_api_key_p_12345678",
                "sk-secret-not-in-sidecar",
            )
            .unwrap();
        }

        assert!(!ticket.is_current(), "vault 写入后本进程凭据票据必须失效");
        assert!(
            !peer_ticket.is_current(),
            "vault 写入后跨进程独立 GateEpochTicket 同样必须立即失效"
        );
        // 核验 sidecar 文件绝不含任何凭据明文（固定 64B 计数头）。
        let sidecar_bytes = std::fs::read(locks_dir.join("credential.gate-epoch")).unwrap();
        assert_eq!(sidecar_bytes.len(), 64);
        assert!(
            !sidecar_bytes
                .windows("sk-secret".len())
                .any(|w| w == b"sk-secret"),
            "credential.gate-epoch 绝不能包含任何 secret 内容"
        );
    }

    #[test]
    fn credential_version_ticket_isolated_across_different_vault_lock_dirs() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let locks_a = dir_a.path().join("vault-locks");
        let locks_b = dir_b.path().join("vault-locks");

        let ticket_a = capture_credential_version_ticket_at(&locks_a);
        let ticket_b = capture_credential_version_ticket_at(&locks_b);
        assert!(ticket_a.is_current());
        assert!(ticket_b.is_current());

        bump_credential_gate_epoch_cross_process_at_for_test(&locks_a).unwrap();
        assert!(!ticket_a.is_current(), "dir_a 递增应使 ticket_a 失效");
        assert!(
            ticket_b.is_current(),
            "不同 HOME/vault-locks 目录的 ticket_b 不得被串扰"
        );

        let ticket_a2 = capture_credential_version_ticket_at(&locks_a);
        bump_credential_dir_version_for_test(&locks_a);
        assert!(
            !ticket_a2.is_current(),
            "dir_a 目录计数递增应使 ticket_a2 失效"
        );
        assert!(
            ticket_b.is_current(),
            "dir_a 目录计数递增不得串扰 dir_b 的 ticket_b"
        );

        let ticket_a3 = capture_credential_version_ticket_at(&locks_a);
        bump_credential_version_at_for_test(&locks_a);
        assert!(
            !ticket_a3.is_current(),
            "dir_a 全局+目录递增应使 ticket_a3 失效"
        );
        assert!(
            ticket_b.is_current(),
            "dir_a 全局+目录递增不得串扰独立目录 dir_b 的 ticket_b"
        );
    }

    #[test]
    fn in_memory_fake_oauth_and_auth_clear_never_bump_home_vault_locks_ticket() {
        let _home_lock = crate::HOME_LOCK.lock();
        let dir = tempfile::tempdir().unwrap();
        let prev_home = std::env::var("HOME").ok();
        let prev_up = std::env::var("USERPROFILE").ok();
        struct Restore {
            home: Option<String>,
            up: Option<String>,
        }
        impl Drop for Restore {
            fn drop(&mut self) {
                match &self.home {
                    Some(v) => std::env::set_var("HOME", v),
                    None => std::env::remove_var("HOME"),
                }
                match &self.up {
                    Some(v) => std::env::set_var("USERPROFILE", v),
                    None => std::env::remove_var("USERPROFILE"),
                }
            }
        }
        let _restore = Restore {
            home: prev_home,
            up: prev_up,
        };
        std::env::set_var("HOME", dir.path());
        std::env::set_var("USERPROFILE", dir.path());

        let locks_dir = dir.path().join(".kaya").join("vault-locks");
        let ticket = capture_credential_version_ticket_at(&locks_dir);
        assert!(ticket.is_current());

        // 1) 纯内存 FakeOAuthKeychain 写/删不得污染当前 $HOME/.kaya/vault-locks 票据
        let kc = FakeOAuthKeychain::default();
        let bundle = OAuthTokenBundle {
            access_token: "at-mem-iso".into(),
            refresh_token: "rt-mem-iso".into(),
            expires_at: 2_000_000_000,
            account_id: None,
            device_id: "dev-mem-iso".into(),
        };
        oauth_token_set_with(&kc, "p_ab12cd34", OAuthStorageMode::Single, &bundle).unwrap();
        oauth_token_delete_with(&kc, "p_ab12cd34", OAuthStorageMode::Single).unwrap();
        assert!(
            ticket.is_current(),
            "纯内存 FakeOAuthKeychain 写/删绝不可推进当前 HOME 的 vault-locks 凭据票据"
        );

        // 2) 纯内存 FakeSecretsBackend(lock_root=None) 清理 auth token 同样不得污染该票据
        let fake_be = FakeSecretsBackend::new();
        fake_be
            .set(
                keychain_service(Region::Cn, false),
                LEGACY_AUTH_REFRESH_ACCOUNT,
                "rt-dead",
            )
            .unwrap();
        assert!(auth_token_clear_if_matches_with(
            &fake_be,
            BlobLayout::Legacy,
            Region::Cn,
            false,
            "rt-dead"
        )
        .unwrap());
        assert!(
            ticket.is_current(),
            "纯内存 FakeSecretsBackend(lock_root=None) 清理 auth token 绝不可污染当前 HOME 票据"
        );

        // 3) 绑定真实 locks_dir 的 VaultOAuthKeychain 写入必须使该目录票据立即失效
        let mut real_like_be = FakeSecretsBackend::new();
        real_like_be.lock_root = Some(locks_dir.clone());
        let vault_kc = VaultOAuthKeychain {
            be: Arc::new(real_like_be),
            service: oauth_service(Region::Cn, false),
            region: Region::Cn,
            staging: false,
        };
        oauth_token_set_with(&vault_kc, "p_ab12cd34", OAuthStorageMode::Single, &bundle).unwrap();
        assert!(
            !ticket.is_current(),
            "绑定真实 vault-locks 锁根的 VaultOAuthKeychain 写入必须推进该目录票据"
        );
    }
}
