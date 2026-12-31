//! 使用情况统计上报(2026-09-04,spec: docs/superpowers/specs/2026-09-04-usage-analytics-design.md)。
//! 前端心跳引擎聚批后调本命令;身份由 chat_access_token 的 JWT 承载,
//! body 只含节拍数组,无任何 PII。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct UsageBeat {
    pub client_event_id: String,
    pub occurred_at: String,
    pub local_date: String,
    pub active_seconds: u32,
    pub platform: String,
    pub app_version: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct UsageReportArgs {
    pub beats: Vec<UsageBeat>,
}

/// 上报一批心跳到账号与用量服务端。失败(网络/5xx/401 重试后仍败)返回 Err,
/// 前端缓冲留下次重试;幂等由服务端 (user_id, client_event_id) 唯一约束承载。
#[tauri::command]
pub async fn usage_report_beats<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    auth_state: tauri::State<'_, crate::auth_tauri::AuthState>,
    args: UsageReportArgs,
) -> Result<(), String> {
    if args.beats.is_empty() || args.beats.len() > 100 {
        return Err("beats must be 1-100 items".into());
    }
    // staging/region 取值与 llm_commands.rs:252-255 同一来源,
    // 避免 dev/prod 切换瞬间错位。
    let staging = auth_state
        .staging
        .load(std::sync::atomic::Ordering::Relaxed);
    let region = auth_state.region();
    let token = crate::auth_tauri::chat_access_token_for_scope(
        &app,
        &auth_state,
        staging,
        false,
        kaya_core::net::proxy::ProxyScope::Usage,
    )
    .await?;
    let url = format!(
        "{}/user/usage/heartbeat",
        crate::auth_region::users_base(region, staging)
    );
    // 应用级代理(2026-10-30):走代理感知构造器;运行态不可用 → 既有
    // network 失败路径(固定文案,不回显配置 / 凭据细节)。
    let make_client = || {
        kaya_core::net::proxy_reqwest::build_reqwest12_for(
            kaya_core::net::proxy::ProxyScope::Usage,
            reqwest::Client::builder().timeout(std::time::Duration::from_secs(10)),
        )
        .map_err(|_| kaya_core::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE.to_string())
    };
    let client = make_client()?;
    let body = serde_json::json!({ "beats": args.beats });
    let mut resp = client
        .post(&url)
        .bearer_auth(&token)
        .json(&body)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    // 401 → 强制 refresh(绕过 10min 缓存)重放一次(yunhou_chat W5 同款)。
    if resp.status().as_u16() == 401 {
        let fresh = crate::auth_tauri::chat_access_token_for_scope(
            &app,
            &auth_state,
            staging,
            true,
            kaya_core::net::proxy::ProxyScope::Usage,
        )
        .await?;
        let client = make_client()?;
        resp = client
            .post(&url)
            .bearer_auth(&fresh)
            .json(&body)
            .send()
            .await
            .map_err(|e| e.to_string())?;
    }
    if !resp.status().is_success() {
        return Err(format!(
            "usage report failed: http {}",
            resp.status().as_u16()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// wire tripwire:前端 TS 发来的 snake_case payload 必须能反序列化。
    #[test]
    fn usage_report_args_deserializes_js_payload() {
        let json = serde_json::json!({
            "beats": [{
                "client_event_id": "22222222-2222-2222-2222-222222222222",
                "occurred_at": "2026-09-04T10:00:00.000+08:00",
                "local_date": "2026-09-04",
                "active_seconds": 300,
                "platform": "macos",
                "app_version": "2.1.14"
            }]
        });
        let args: UsageReportArgs = serde_json::from_value(json).unwrap();
        assert_eq!(args.beats.len(), 1);
        assert_eq!(args.beats[0].active_seconds, 300);
        assert_eq!(args.beats[0].platform, "macos");
    }

    /// 防回退 tripwire:camelCase payload 必须拒(wire 是 snake_case)。
    #[test]
    fn usage_report_args_rejects_camel_case_payload() {
        let json = serde_json::json!({
            "beats": [{
                "clientEventId": "x",
                "occurredAt": "t",
                "localDate": "d",
                "activeSeconds": 1,
                "platform": "macos",
                "appVersion": "v"
            }]
        });
        assert!(serde_json::from_value::<UsageReportArgs>(json).is_err());
    }
}
