//! Round-137: 账号服务端 `POST /auth/refresh` 的响应类型 + EntitlementSnapshot
//! 映射 + HTTP 状态错误分类。
//!
//! 契约(对照账号服务端 `/auth/refresh` 响应结构 +
//! `internal/service/auth.go:137-161` 验证):
//! - 响应是 envelope `{"code": 0, "data": {...}}`,payload 在 data 层
//! - 每次调用都 rotate:旧 refresh_token 立即失效,重放触发
//!   `RevokeFamilyByUserApp`(family = (user, app),kaya 跟官网
//!   web 端共享同一 `app_id` → 共享 family)
//! - 401 = token 无效/已 rotate/已 revoke,**零重试**;429/5xx/网络 = 可退避;
//!   白名单外 status(400/403/404/…)= Fatal,不可重试也不清 keychain
//!   (重试 = 重放同一 refresh_token,与重放攻击同形)
//! - `subscription.expires_at: null` + `has_access: true` = 历史行"永不过期"
//!
//! 详见 `docs/superpowers/specs/2026-07-30-kaya-yunhou-oauth-integration-design.md` §5.1 §6.5

// 消费方是 `fetch_user_via_refresh`(auth_tauri.rs)的非 mock 分支 ——
// mock-auth build 下这些类型无人使用,allow 保留防 warning。
#![allow(dead_code)]

use crate::auth_state::{EntitlementSnapshot, Plan, Status};
use serde::Deserialize;

/// `has_access=true` 但 `expires_at=null`(历史 NULL 行,"永不过期")时给的
/// 固定远未来哨兵,让 `EntitlementSnapshot::has_paid_access` 的 expiry 检查通过。
/// 不能按 now 计算:每次映射都得到不同日期,会被 `entitlement_changed` 当成
/// 真实权益变化并重复发布 auth:entitlement-updated(目录 401 强刷时形成无界循环)。
const NEVER_EXPIRES_SENTINEL: &str = "9999-12-31T23:59:59Z";

pub(crate) fn never_expires_sentinel() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(NEVER_EXPIRES_SENTINEL)
        .expect("never-expires sentinel must be a valid RFC 3339 timestamp")
        .with_timezone(&chrono::Utc)
}

/// `/auth/refresh` 错误分类。调用方按类别决定重试策略(spec §7.1)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshError {
    /// 401 — token 无效/已 rotate/已 revoke。**零重试**:
    /// 重放 revoked token 触发 `RevokeFamilyByUserApp`,把 web 端也踢下线。
    Unauthorized,
    /// 429 / 5xx / 超时 / 网络 — 可退避重试,token 可能仍有效,不清 keychain。
    Network(String),
    /// 其他非 2xx(400/403/404 等白名单外 status)— **不可重试**但也
    /// **不清 keychain**(review 修复:重试 = 原样重放同一 refresh_token,
    /// 在严格 rotation 端点上与重放攻击同形,有 family revoke 风险;
    /// 而 token 死亡只有 401 才是信号,403/404 多半是 WAF / 部署问题,
    /// 误清 keychain 会把用户静默登出)。fail-closed:白名单(429/5xx)
    /// 之外的 status 一律落这里,日志后等下个 1h 周期自然自愈。
    Fatal(String),
}

impl std::fmt::Display for RefreshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RefreshError::Unauthorized => write!(f, "refresh unauthorized (token dead)"),
            RefreshError::Network(e) => write!(f, "{e}"),
            RefreshError::Fatal(e) => write!(f, "{e}"),
        }
    }
}

/// 白名单分类(review 修复,原来非 401 一律归 Network 可重试):
/// - 401 → Unauthorized(不可重试,调用方清 keychain + logged-out)
/// - 429 / 5xx → Network(可退避重试 —— 限流/服务端抖动,token 仍有效)
/// - 其余(400/403/404/…)→ Fatal(**不可重试**:重试即重放同一
///   refresh_token;也不清 keychain,401 才是 token 死亡的唯一信号)
///
/// 前置条件:调用方必须先判 `is_success()`,只对非 2xx 调用本函数。
/// 2xx 没有错误可分类,误传进来 debug build 直接 panic。
pub fn classify_refresh_http_status(status: u16) -> RefreshError {
    debug_assert!(
        !(200..300).contains(&status),
        "classify called on 2xx — caller must gate on is_success() first"
    );
    match status {
        401 => RefreshError::Unauthorized,
        429 | 500..=599 => RefreshError::Network(format!("refresh failed: {status}")),
        _ => RefreshError::Fatal(format!("refresh rejected (no retry): {status}")),
    }
}

#[derive(Debug, Deserialize)]
pub struct RefreshEnvelope {
    /// 账号服务端 envelope 的业务码,0 = 成功。HTTP 200 但 code 非零时
    /// data 可能缺字段,调用方按网络类错误处理(可退避,不动 keychain)。
    #[serde(default)]
    pub code: i64,
    pub data: RefreshData,
}

#[derive(Deserialize)]
pub struct RefreshData {
    pub access_token: String,
    pub refresh_token: String,
    pub user: RefreshUser,
    /// 账号服务端实现里总是非 null,但按 Option 反序列化防御契约变更。
    pub subscription: Option<RefreshSubscription>,
}

// 手写 redacted Debug:access_token / refresh_token 是 keychain 级 secret,
// derive(Debug) 会让任何 `eprintln!("{data:?}")` 把双 token dump 进日志。
impl std::fmt::Debug for RefreshData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RefreshData")
            .field(
                "access_token",
                &format_args!("<redacted len={}>", self.access_token.len()),
            )
            .field(
                "refresh_token",
                &format_args!("<redacted len={}>", self.refresh_token.len()),
            )
            .field("user", &self.user)
            .field("subscription", &self.subscription)
            .finish()
    }
}

#[derive(Deserialize)]
pub struct RefreshUser {
    pub id: String,
    pub nickname: Option<String>,
    pub email: Option<String>,
}

// nickname / email 是 PII,同样不落 Debug 明文,只记 is_some。
impl std::fmt::Debug for RefreshUser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RefreshUser")
            .field("id", &self.id)
            .field("nickname", &self.nickname.is_some())
            .field("email", &self.email.is_some())
            .finish()
    }
}

#[derive(Debug, Deserialize)]
pub struct RefreshSubscription {
    pub plan_id: String,
    pub has_access: bool,
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// 账号服务端 `/auth/refresh` 的 data 层 → 本地 EntitlementSnapshot。
///
/// - `has_access` 是服务端算的(`plan.IsActive && plan.Apps.contains(appID)`),
///   本地直接采信:`true` → Active,`false` → Expired(chat 拒但 plan 保留给 UI);
///   原样落 snapshot.has_access,UI 据此区分「真过期」和「订阅有效但未覆盖
///   kaya 桌面端」(spec §12 风险行)
/// - `expires_at: null` + has_access → 远未来哨兵("永不过期"历史行)
/// - `has_access=false` 时 expires_at 原样保留(不再丢弃):expires 在未来 +
///   has_access=false = 订阅有效但 plan 不覆盖 kaya,UI 显示「未覆盖桌面端」
///   而不是「已过期→续费」(续费解决不了 plan.apps 配置);expires 已过/为
///   null 才是真过期,显示续费 CTA
/// - 未知 plan_id(含无订阅的 "")→ Trial 字段位,deny 由 status=Expired 保证
pub fn map_refresh_data_to_snapshot(data: &RefreshData, provider: &str) -> EntitlementSnapshot {
    let now = chrono::Utc::now();
    let (plan, status, has_access, expires) = match &data.subscription {
        Some(sub) => {
            let plan = match sub.plan_id.as_str() {
                "monthly" => Plan::Monthly,
                "yearly" => Plan::Yearly,
                _ => Plan::Trial,
            };
            if sub.has_access {
                let expires = sub.expires_at.or_else(|| Some(never_expires_sentinel()));
                (plan, Status::Active, true, expires)
            } else {
                (plan, Status::Expired, false, sub.expires_at)
            }
        }
        None => (Plan::Trial, Status::Expired, false, None),
    };
    EntitlementSnapshot {
        user_id: data.user.id.clone(),
        provider: provider.into(),
        nickname: data.user.nickname.clone(),
        email: data.user.email.clone(),
        trial_started_at: None,
        trial_expires_at: if plan == Plan::Trial { expires } else { None },
        subscription_expires_at: if plan != Plan::Trial { expires } else { None },
        plan,
        status,
        has_access,
        verified_at: now,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn envelope_json(subscription: &str) -> String {
        format!(
            r#"{{"code":0,"data":{{"access_token":"at_new","refresh_token":"rt_new","user":{{"id":"u1","nickname":null,"email":null}},"subscription":{subscription}}}}}"#
        )
    }

    #[test]
    fn classify_401_is_unauthorized() {
        assert_eq!(
            classify_refresh_http_status(401),
            RefreshError::Unauthorized
        );
    }

    #[test]
    fn fatal_display_prefix_is_cross_crate_contract() {
        // tripwire(2026-08-31 R1):kaya-core
        // `llm/yunhou_chat.rs::map_refresh_error` 用
        // `starts_with("refresh rejected")` 把 Fatal 归类为**不可重试**
        // (stringly 跨 crate 契约 —— RefreshError 是 src-tauri 类型,
        // kaya-core 只能拿到 to_string())。format 串一改,kaya-core 会把
        // Fatal 误分类为可重试 → chat token 刷新失败路径重放死
        // refresh_token → 服务端 RevokeFamilyByUserApp(family revoke,
        // 见本文件头注释)。改 format 串必须同步改 map_refresh_error。
        for status in [400u16, 403, 404] {
            let e = classify_refresh_http_status(status);
            assert!(matches!(e, RefreshError::Fatal(_)));
            assert!(
                e.to_string().starts_with("refresh rejected"),
                "Fatal display 前缀契约被破坏: {e}"
            );
        }
        // 反向:Unauthorized / Network 不得撞该前缀(否则会被 kaya-core
        // 误归为 Fatal 不可重试,断网抖动直接放弃重试)。
        assert!(!RefreshError::Unauthorized
            .to_string()
            .starts_with("refresh rejected"));
        assert!(!classify_refresh_http_status(503)
            .to_string()
            .starts_with("refresh rejected"));
        assert!(!classify_refresh_http_status(429)
            .to_string()
            .starts_with("refresh rejected"));
    }

    #[test]
    fn classify_429_and_5xx_are_network() {
        assert_eq!(
            classify_refresh_http_status(429),
            RefreshError::Network("refresh failed: 429".into())
        );
        assert_eq!(
            classify_refresh_http_status(500),
            RefreshError::Network("refresh failed: 500".into())
        );
        assert_eq!(
            classify_refresh_http_status(503),
            RefreshError::Network("refresh failed: 503".into())
        );
    }

    #[test]
    fn classify_other_4xx_is_fatal_not_retryable() {
        // review 修复:白名单外 status 一律 Fatal(不可重试)——
        // 归 Network 会让退避重试原样重放同一 refresh_token,
        // 在严格 rotation 端点上与重放攻击同形(family revoke 风险)。
        for status in [400u16, 403, 404, 408, 418] {
            assert!(
                matches!(classify_refresh_http_status(status), RefreshError::Fatal(_)),
                "status {status} must be Fatal (no retry)"
            );
        }
        // 边界:499 不是 5xx,也落 Fatal。
        assert!(matches!(
            classify_refresh_http_status(499),
            RefreshError::Fatal(_)
        ));
    }

    #[test]
    fn envelope_deserializes_nested_data() {
        let env: RefreshEnvelope = serde_json::from_str(&envelope_json(
            r#"{"plan_id":"monthly","has_access":true,"expires_at":"2026-12-31T00:00:00Z"}"#,
        ))
        .unwrap();
        assert_eq!(env.data.access_token, "at_new");
        assert_eq!(env.data.refresh_token, "rt_new");
        assert_eq!(env.data.user.id, "u1");
        assert!(env.data.user.nickname.is_none());
        let sub = env.data.subscription.unwrap();
        assert_eq!(sub.plan_id, "monthly");
        assert!(sub.has_access);
    }

    #[test]
    fn map_monthly_active_allows_chat() {
        let env: RefreshEnvelope = serde_json::from_str(&envelope_json(
            r#"{"plan_id":"monthly","has_access":true,"expires_at":"2099-12-31T00:00:00Z"}"#,
        ))
        .unwrap();
        let snap = map_refresh_data_to_snapshot(&env.data, "wechat");
        assert_eq!(snap.plan, Plan::Monthly);
        assert_eq!(snap.status, Status::Active);
        assert!(snap.has_access);
        assert!(snap.has_paid_access());
        assert!(snap.subscription_expires_at.is_some());
        assert!(snap.trial_expires_at.is_none());
    }

    #[test]
    fn map_provider_github_is_preserved() {
        // intl 快照的 provider 必须原样透传 "github"(前端按它显示登录方式)。
        let env: RefreshEnvelope = serde_json::from_str(&envelope_json(
            r#"{"plan_id":"monthly","has_access":true,"expires_at":"2099-12-31T00:00:00Z"}"#,
        ))
        .unwrap();
        let snap = map_refresh_data_to_snapshot(&env.data, "github");
        assert_eq!(snap.provider, "github");
        // cn 语义不变
        let cn = map_refresh_data_to_snapshot(&env.data, "wechat");
        assert_eq!(cn.provider, "wechat");
    }

    #[test]
    fn map_provider_google_is_preserved() {
        let env: RefreshEnvelope = serde_json::from_str(&envelope_json(
            r#"{"plan_id":"monthly","has_access":true,"expires_at":"2099-12-31T00:00:00Z"}"#,
        ))
        .unwrap();
        let snap = map_refresh_data_to_snapshot(&env.data, "google");
        assert_eq!(snap.provider, "google");
    }

    #[test]
    fn map_yearly_active() {
        let env: RefreshEnvelope = serde_json::from_str(&envelope_json(
            r#"{"plan_id":"yearly","has_access":true,"expires_at":"2099-01-01T00:00:00Z"}"#,
        ))
        .unwrap();
        let snap = map_refresh_data_to_snapshot(&env.data, "wechat");
        assert_eq!(snap.plan, Plan::Yearly);
        assert!(snap.has_paid_access());
    }

    #[test]
    fn map_null_expires_at_with_access_gets_sentinel_and_allows() {
        // 历史 NULL 行:永不过期 → 哨兵日期,has_paid_access 必须通过
        let env: RefreshEnvelope = serde_json::from_str(&envelope_json(
            r#"{"plan_id":"monthly","has_access":true,"expires_at":null}"#,
        ))
        .unwrap();
        let snap = map_refresh_data_to_snapshot(&env.data, "wechat");
        assert_eq!(snap.status, Status::Active);
        assert!(snap.has_paid_access());
    }

    #[test]
    fn map_null_expires_at_sentinel_is_stable_across_refreshes() {
        let raw = envelope_json(r#"{"plan_id":"monthly","has_access":true,"expires_at":null}"#);
        let first: RefreshEnvelope = serde_json::from_str(&raw).unwrap();
        let second: RefreshEnvelope = serde_json::from_str(&raw).unwrap();
        let a = map_refresh_data_to_snapshot(&first.data, "wechat");
        let b = map_refresh_data_to_snapshot(&second.data, "wechat");
        assert_eq!(a.subscription_expires_at, b.subscription_expires_at);
        assert!(!crate::auth_tauri::entitlement_changed(Some(&a), &b));
    }

    #[test]
    fn map_no_access_preserves_plan_but_denies() {
        // §12 风险行:plan.apps 不含桌面端 app_id → has_access=false,
        // UI 需要 plan + expires 显示"订阅有效但未覆盖 kaya 桌面端",
        // 但 chat 必须拒
        let env: RefreshEnvelope = serde_json::from_str(&envelope_json(
            r#"{"plan_id":"monthly","has_access":false,"expires_at":"2099-12-31T00:00:00Z"}"#,
        ))
        .unwrap();
        let snap = map_refresh_data_to_snapshot(&env.data, "wechat");
        assert_eq!(snap.plan, Plan::Monthly);
        assert_eq!(snap.status, Status::Expired);
        assert!(!snap.has_access);
        assert!(!snap.has_paid_access());
        // expires 保留:expires 在未来 + has_access=false 是 UI 区分
        // 「未覆盖桌面端」vs「真过期」的唯一信号
        assert!(snap.subscription_expires_at.is_some());
    }

    #[test]
    fn map_null_subscription_denies() {
        let env: RefreshEnvelope = serde_json::from_str(&envelope_json("null")).unwrap();
        let snap = map_refresh_data_to_snapshot(&env.data, "wechat");
        assert_eq!(snap.plan, Plan::Trial);
        assert_eq!(snap.status, Status::Expired);
        assert!(!snap.has_paid_access());
    }

    #[test]
    fn map_trial_plan_uses_trial_fields() {
        let env: RefreshEnvelope = serde_json::from_str(&envelope_json(
            r#"{"plan_id":"trial","has_access":true,"expires_at":"2099-01-01T00:00:00Z"}"#,
        ))
        .unwrap();
        let snap = map_refresh_data_to_snapshot(&env.data, "wechat");
        assert_eq!(snap.plan, Plan::Trial);
        assert!(snap.trial_expires_at.is_some());
        assert!(snap.subscription_expires_at.is_none());
        assert!(snap.has_paid_access());
    }

    #[test]
    fn map_active_with_past_expires_at_denies_chat() {
        // has_access=true 但 expires_at 已过:服务端说 active,本地 expiry
        // 检查仍必须拒(双保险 —— has_paid_access 不信任 status 单字段)
        let env: RefreshEnvelope = serde_json::from_str(&envelope_json(
            r#"{"plan_id":"monthly","has_access":true,"expires_at":"2020-01-01T00:00:00Z"}"#,
        ))
        .unwrap();
        let snap = map_refresh_data_to_snapshot(&env.data, "wechat");
        assert_eq!(snap.status, Status::Active);
        assert!(!snap.has_paid_access());
    }

    #[test]
    fn map_no_access_with_null_expires_denies() {
        // has_access=false + expires_at=null:sentinel 只给 has_access=true
        // 的路径,这条路径不得意外拿到远未来日期
        let env: RefreshEnvelope = serde_json::from_str(&envelope_json(
            r#"{"plan_id":"monthly","has_access":false,"expires_at":null}"#,
        ))
        .unwrap();
        let snap = map_refresh_data_to_snapshot(&env.data, "wechat");
        assert_eq!(snap.status, Status::Expired);
        assert!(!snap.has_access);
        assert!(snap.subscription_expires_at.is_none());
        assert!(!snap.has_paid_access());
    }

    #[test]
    fn debug_output_redacts_tokens_and_pii() {
        let env: RefreshEnvelope = serde_json::from_str(
            r#"{"code":0,"data":{"access_token":"at_secret_value","refresh_token":"rt_secret_value","user":{"id":"u1","nickname":"张三","email":"a@b.com"},"subscription":{"plan_id":"monthly","has_access":true,"expires_at":null}}}"#,
        )
        .unwrap();
        let dbg = format!("{:?}", env.data);
        assert!(
            !dbg.contains("at_secret_value"),
            "access_token leaked: {dbg}"
        );
        assert!(
            !dbg.contains("rt_secret_value"),
            "refresh_token leaked: {dbg}"
        );
        assert!(!dbg.contains("张三"), "nickname leaked: {dbg}");
        assert!(!dbg.contains("a@b.com"), "email leaked: {dbg}");
        assert!(
            dbg.contains("<redacted len=15>"),
            "missing redaction: {dbg}"
        );
    }
}
