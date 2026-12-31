//! Round-130 (kaya 登录/订阅接入): Entitlement 数据结构.
//!
//! 单一事实源在 yunhouai.com，kaya 本地只是缓存视图。
//! 不要把 EntitlementSnapshot 写到 disk；离线时用最后一次 in-memory 缓存。
//!
//! 详见 `docs/superpowers/specs/2026-07-29-kaya-auth-subscription-design.md` §6.4

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Plan {
    Trial,
    Monthly,
    Yearly,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Active,
    Expired,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntitlementSnapshot {
    pub user_id: String,
    /// CN 限定，只支持微信。保留字段以匹配 yunhouai.com schema。
    pub provider: String,
    pub nickname: Option<String>,
    pub email: Option<String>,
    pub plan: Plan,
    pub status: Status,
    /// 服务端 `/auth/refresh` 原样透传的 `has_access`
    /// (`plan.IsActive` 且 `plan.Apps` 覆盖当前桌面端 app_id)。
    /// UI 用它区分「真过期」和「订阅有效但未覆盖 kaya 桌面端」
    /// (status=Expired 同时覆盖两种,单看 status 分不出来)。
    pub has_access: bool,
    pub trial_started_at: Option<chrono::DateTime<chrono::Utc>>,
    pub trial_expires_at: Option<chrono::DateTime<chrono::Utc>>,
    pub subscription_expires_at: Option<chrono::DateTime<chrono::Utc>>,
    /// 本地字段 —— 每次 fetch_entitlement 时设为 now()。不持久化。
    pub verified_at: chrono::DateTime<chrono::Utc>,
}

impl EntitlementSnapshot {
    /// 付费级功能(内置模型 / coding 模式 / IM 渠道)是否可用。
    /// trial_active 看 trial_expires_at；monthly/yearly active 看 subscription_expires_at。
    /// 前端 auth store 镜像此逻辑(hasPaidAccess)。2026-08-25 两级门禁改名
    /// (原 is_chat_allowed —— chat 已改为登录门,名字不再符实)。
    pub fn has_paid_access(&self) -> bool {
        let now = chrono::Utc::now();
        match (&self.plan, &self.status) {
            (Plan::Trial, Status::Active) => {
                self.trial_expires_at.map(|exp| exp > now).unwrap_or(false)
            }
            (Plan::Monthly | Plan::Yearly, Status::Active) => self
                .subscription_expires_at
                .map(|exp| exp > now)
                .unwrap_or(false),
            _ => false,
        }
    }

    /// trial 还剩几天。非 trial 状态返回 None。
    #[allow(dead_code)] // 见 has_paid_access(2026-08-25 两级门禁改名)
    pub fn trial_days_remaining(&self) -> Option<i64> {
        if !matches!((&self.plan, &self.status), (Plan::Trial, Status::Active)) {
            return None;
        }
        self.trial_expires_at.map(|exp| {
            let now = chrono::Utc::now();
            (exp - now).num_days().max(0)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Utc};

    fn snapshot_with_trial(expires_in_days: i64) -> EntitlementSnapshot {
        EntitlementSnapshot {
            user_id: "usr_test".into(),
            provider: "wechat".into(),
            nickname: Some("test".into()),
            email: Some("t@e.com".into()),
            plan: Plan::Trial,
            status: Status::Active,
            has_access: true,
            trial_started_at: Some(Utc::now() - Duration::days(1)),
            trial_expires_at: Some(Utc::now() + Duration::days(expires_in_days)),
            subscription_expires_at: None,
            verified_at: Utc::now(),
        }
    }

    #[test]
    fn trial_active_with_future_expiry_allows_paid() {
        assert!(snapshot_with_trial(5).has_paid_access());
    }

    #[test]
    fn trial_active_with_past_expiry_blocks_paid() {
        assert!(!snapshot_with_trial(-1).has_paid_access());
    }

    #[test]
    fn expired_status_blocks_paid() {
        let mut s = snapshot_with_trial(5);
        s.status = Status::Expired;
        assert!(!s.has_paid_access());
    }

    #[test]
    fn cancelled_status_blocks_paid() {
        let mut s = snapshot_with_trial(5);
        s.status = Status::Cancelled;
        assert!(!s.has_paid_access());
    }

    #[test]
    fn monthly_active_with_future_expiry_allows_paid() {
        let mut s = snapshot_with_trial(5);
        s.plan = Plan::Monthly;
        s.status = Status::Active;
        s.subscription_expires_at = Some(Utc::now() + Duration::days(15));
        assert!(s.has_paid_access());
    }

    #[test]
    fn monthly_active_with_past_expiry_blocks_paid() {
        let mut s = snapshot_with_trial(5);
        s.plan = Plan::Monthly;
        s.status = Status::Active;
        s.subscription_expires_at = Some(Utc::now() - Duration::days(1));
        assert!(!s.has_paid_access());
    }

    #[test]
    fn trial_days_remaining_zero_when_expired() {
        let s = snapshot_with_trial(-1);
        assert_eq!(s.trial_days_remaining(), Some(0));
    }

    #[test]
    fn trial_days_remaining_none_when_not_trial() {
        let mut s = snapshot_with_trial(5);
        s.plan = Plan::Monthly;
        assert_eq!(s.trial_days_remaining(), None);
    }

    #[test]
    fn trial_days_remaining_correct_for_3_days() {
        let s = snapshot_with_trial(3);
        let days = s.trial_days_remaining().unwrap();
        // 允许 2~3 天的抖动（取整 + 几秒误差）
        assert!((2..=3).contains(&days), "got {days}");
    }

    #[test]
    fn snapshot_serializes_as_lowercase_enums() {
        let s = snapshot_with_trial(5);
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains("\"plan\":\"trial\""), "json: {json}");
        assert!(json.contains("\"status\":\"active\""), "json: {json}");
        assert!(json.contains("\"provider\":\"wechat\""), "json: {json}");
    }

    #[test]
    fn snapshot_deserializes_from_lowercase() {
        let json = r#"{
            "user_id": "u1",
            "provider": "wechat",
            "nickname": null,
            "email": null,
            "plan": "monthly",
            "status": "active",
            "has_access": true,
            "trial_started_at": null,
            "trial_expires_at": null,
            "subscription_expires_at": "2026-12-31T00:00:00Z",
            "verified_at": "2026-07-29T00:00:00Z"
        }"#;
        let s: EntitlementSnapshot = serde_json::from_str(json).unwrap();
        assert_eq!(s.user_id, "u1");
        assert_eq!(s.plan, Plan::Monthly);
        assert_eq!(s.status, Status::Active);
    }
}
