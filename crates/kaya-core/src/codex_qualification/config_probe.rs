//! Task 2 配置选择核验：`config/read` + `modelProvider/list` 的安全投影。
//!
//! `EffectiveProvider::from_responses` 只读取四个字段——生效配置的
//! `model`/`model_provider`、`defaultProviderId` 与目标 provider 行的
//! `baseUrl`/`settings`（customGateway 形态 + environmentVariable 的
//! `envKey`）——并逐项与受控配置闭集（launch.rs 钉死的
//! model/provider/env_key/endpoint）比对；任何不符、缺失、重复或默认
//! provider 漂移都按 `policy_config` fail-closed。不读取 layers、origins
//! 内容或任何 token/凭据字段，不保存或打印原响应。
//!
//! wire API 不能从这里推断：本投影只证明配置选择与 provider 元数据，
//! 真实 `/v1/responses` 路径由后续 Task 3+ 证明。

use std::net::SocketAddr;

use serde_json::Value;

use super::launch::{EXPECTED_MODEL, FIXTURE_PROVIDER, GATEWAY_TOKEN_ENV};
use super::ProbeError;

/// 合成响应投影：只有配置闭集允许的安全字段，绝无 token/路径/正文。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EffectiveProvider {
    pub(crate) model: String,
    pub(crate) provider_id: String,
    pub(crate) base_url: String,
    pub(crate) env_key: String,
}

impl EffectiveProvider {
    /// 从两个正式响应中投影生效 provider；只读上述闭集字段。
    ///
    /// `endpoint` 是启动策略钉死的精确允许端点；provider 行的 `baseUrl`
    /// 必须逐字等于 `http://{endpoint}/v1`。任何不符返回 `PolicyConfig`，
    /// 不回显响应内容。
    pub(crate) fn from_responses(
        config: &Value,
        providers: &Value,
        endpoint: SocketAddr,
    ) -> Result<Self, ProbeError> {
        let expected_base_url = format!("http://{endpoint}/v1");
        // 生效配置：只取 config.config.model / model_provider。
        let config_obj = config
            .get("config")
            .and_then(Value::as_object)
            .ok_or(ProbeError::PolicyConfig)?;
        let model = config_obj
            .get("model")
            .and_then(Value::as_str)
            .ok_or(ProbeError::PolicyConfig)?;
        // 模型必须与受控配置闭集钉死的值逐字相等（与 launch 写入共用
        // 同一 EXPECTED_MODEL 常量，两侧不可能漂移）。
        if model != EXPECTED_MODEL {
            return Err(ProbeError::PolicyConfig);
        }
        let model = model.to_string();
        let provider_id = config_obj
            .get("model_provider")
            .and_then(Value::as_str)
            .ok_or(ProbeError::PolicyConfig)?
            .to_string();
        if provider_id != FIXTURE_PROVIDER {
            return Err(ProbeError::PolicyConfig);
        }

        // 默认 provider 漂移：config 选的 provider 必须就是默认 provider。
        let default_provider_id = providers
            .get("defaultProviderId")
            .and_then(Value::as_str)
            .ok_or(ProbeError::PolicyConfig)?;
        if default_provider_id != provider_id {
            return Err(ProbeError::PolicyConfig);
        }

        // 目标行：恰好一个 id 匹配；重复 id 是配置损坏，fail-closed。
        let data = providers
            .get("data")
            .and_then(Value::as_array)
            .ok_or(ProbeError::PolicyConfig)?;
        let mut matched = data
            .iter()
            .filter(|row| row.get("id").and_then(Value::as_str) == Some(provider_id.as_str()));
        let row = matched.next().ok_or(ProbeError::PolicyConfig)?;
        if matched.next().is_some() {
            return Err(ProbeError::PolicyConfig);
        }

        // baseUrl 必须逐字等于受控端点的 /v1 形态；空串/错端点一律拒绝。
        let base_url = row
            .get("baseUrl")
            .and_then(Value::as_str)
            .ok_or(ProbeError::PolicyConfig)?;
        if base_url != expected_base_url {
            return Err(ProbeError::PolicyConfig);
        }

        // 形态闭集：customGateway + environmentVariable + 钉死的 envKey。
        let settings = row
            .get("settings")
            .and_then(Value::as_object)
            .ok_or(ProbeError::PolicyConfig)?;
        if settings
            .get("type")
            .and_then(Value::as_str)
            .ok_or(ProbeError::PolicyConfig)?
            != "customGateway"
        {
            return Err(ProbeError::PolicyConfig);
        }
        let auth = settings
            .get("auth")
            .and_then(Value::as_object)
            .ok_or(ProbeError::PolicyConfig)?;
        if auth
            .get("mode")
            .and_then(Value::as_str)
            .ok_or(ProbeError::PolicyConfig)?
            != "environmentVariable"
        {
            return Err(ProbeError::PolicyConfig);
        }
        let env_key = auth
            .get("envKey")
            .and_then(Value::as_str)
            .ok_or(ProbeError::PolicyConfig)?;
        if env_key != GATEWAY_TOKEN_ENV {
            return Err(ProbeError::PolicyConfig);
        }

        Ok(Self {
            model,
            provider_id,
            base_url: base_url.to_string(),
            env_key: env_key.to_string(),
        })
    }
}

/// `modelProvider/list` 的安全投影（只读 id）：真实 artifact 的
/// `modelProvider/list` 响应里，受控配置追加的 provider 是否确实注册。
/// 只读 `data[].id`，不读 baseUrl / settings / 凭据或任何正文；缺行或
/// 非字符串 id 一律 `PolicyConfig` fail-closed。
pub(crate) fn registered_provider_ids(providers: &Value) -> Result<Vec<String>, ProbeError> {
    let data = providers
        .get("data")
        .and_then(Value::as_array)
        .ok_or(ProbeError::PolicyConfig)?;
    let mut ids = Vec::with_capacity(data.len());
    for row in data {
        ids.push(
            row.get("id")
                .and_then(Value::as_str)
                .ok_or(ProbeError::PolicyConfig)?
                .to_string(),
        );
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn endpoint() -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], 18084))
    }

    /// 合成响应闭集：只有固定 fixture 值，绝无真实凭据。
    fn valid_config() -> Value {
        json!({"config": {"model": "qualification-model", "model_provider": "p0_fixture"}, "origins": {}})
    }

    fn valid_providers() -> Value {
        json!({
            "canChangeDefault": false,
            "defaultProviderId": "p0_fixture",
            "data": [{
                "id": "p0_fixture", "name": "P0 Fixture", "baseUrl": "http://127.0.0.1:18084/v1", "canEdit": false,
                "settings": {"type": "customGateway", "auth": {"mode": "environmentVariable", "envKey": "KAYA_CODEX_P0_GATEWAY_TOKEN"}}
            }]
        })
    }

    #[test]
    fn projection_extracts_only_the_safe_closed_fields() {
        let value =
            EffectiveProvider::from_responses(&valid_config(), &valid_providers(), endpoint())
                .unwrap();
        assert_eq!(value.model, "qualification-model");
        assert_eq!(value.provider_id, "p0_fixture");
        assert_eq!(value.base_url, "http://127.0.0.1:18084/v1");
        assert_eq!(value.env_key, "KAYA_CODEX_P0_GATEWAY_TOKEN");
    }

    #[test]
    fn default_provider_drift_is_rejected() {
        let mut providers = valid_providers();
        providers["defaultProviderId"] = json!("other_provider");
        assert_eq!(
            EffectiveProvider::from_responses(&valid_config(), &providers, endpoint()),
            Err(ProbeError::PolicyConfig)
        );
    }

    #[test]
    fn synchronized_provider_drift_away_from_fixture_provider_is_rejected() {
        let mut config = valid_config();
        config["config"]["model_provider"] = json!("other_provider");
        let mut providers = valid_providers();
        providers["defaultProviderId"] = json!("other_provider");
        providers["data"][0]["id"] = json!("other_provider");
        assert_eq!(
            EffectiveProvider::from_responses(&config, &providers, endpoint()),
            Err(ProbeError::PolicyConfig)
        );
    }

    #[test]
    fn missing_target_row_is_rejected() {
        let mut providers = valid_providers();
        providers["data"] = json!([{
            "id": "other", "name": "Other", "baseUrl": "http://127.0.0.1:18084/v1", "canEdit": false,
            "settings": {"type": "customGateway", "auth": {"mode": "environmentVariable", "envKey": "KAYA_CODEX_P0_GATEWAY_TOKEN"}}
        }]);
        assert_eq!(
            EffectiveProvider::from_responses(&valid_config(), &providers, endpoint()),
            Err(ProbeError::PolicyConfig)
        );
    }

    #[test]
    fn wrong_or_empty_base_url_is_rejected() {
        for base_url in [
            "",
            "http://127.0.0.1:18085/v1",
            "http://127.0.0.1:18084",
            "http://localhost:18084/v1",
        ] {
            let mut providers = valid_providers();
            providers["data"][0]["baseUrl"] = json!(base_url);
            assert_eq!(
                EffectiveProvider::from_responses(&valid_config(), &providers, endpoint()),
                Err(ProbeError::PolicyConfig),
                "base_url {base_url:?} must be rejected"
            );
        }
        // null baseUrl 同样拒绝。
        let mut providers = valid_providers();
        providers["data"][0]["baseUrl"] = Value::Null;
        assert_eq!(
            EffectiveProvider::from_responses(&valid_config(), &providers, endpoint()),
            Err(ProbeError::PolicyConfig)
        );
    }

    #[test]
    fn non_custom_gateway_is_rejected() {
        for settings_type in ["openai", "azure", "chatgpt"] {
            let mut providers = valid_providers();
            providers["data"][0]["settings"]["type"] = json!(settings_type);
            assert_eq!(
                EffectiveProvider::from_responses(&valid_config(), &providers, endpoint()),
                Err(ProbeError::PolicyConfig),
                "settings.type {settings_type:?} must be rejected"
            );
        }
    }

    #[test]
    fn wrong_env_key_is_rejected() {
        for env_key in [
            "OPENAI_API_KEY",
            "KAYA_CODEX_P0_CHILD_TOKEN",
            "",
            "KAYA_CODEX_P0_GATEWAY_TOKEN ",
        ] {
            let mut providers = valid_providers();
            providers["data"][0]["settings"]["auth"]["envKey"] = json!(env_key);
            assert_eq!(
                EffectiveProvider::from_responses(&valid_config(), &providers, endpoint()),
                Err(ProbeError::PolicyConfig),
                "env_key {env_key:?} must be rejected"
            );
        }
    }

    #[test]
    fn missing_model_is_rejected() {
        let mut config = valid_config();
        config["config"] = json!({"model_provider": "p0_fixture"});
        assert_eq!(
            EffectiveProvider::from_responses(&config, &valid_providers(), endpoint()),
            Err(ProbeError::PolicyConfig)
        );
        // model 为 null / 非字符串同样拒绝。
        let mut config = valid_config();
        config["config"]["model"] = Value::Null;
        assert_eq!(
            EffectiveProvider::from_responses(&config, &valid_providers(), endpoint()),
            Err(ProbeError::PolicyConfig)
        );
    }

    #[test]
    fn wrong_model_is_rejected() {
        for model in ["gpt-5", "qualification-model-2", "", "QUALIFICATION-MODEL"] {
            let mut config = valid_config();
            config["config"]["model"] = json!(model);
            assert_eq!(
                EffectiveProvider::from_responses(&config, &valid_providers(), endpoint()),
                Err(ProbeError::PolicyConfig),
                "model {model:?} must be rejected"
            );
        }
    }

    #[test]
    fn duplicate_provider_id_is_rejected() {
        let mut providers = valid_providers();
        let row = providers["data"][0].clone();
        providers["data"] = json!([row.clone(), row]);
        assert_eq!(
            EffectiveProvider::from_responses(&valid_config(), &providers, endpoint()),
            Err(ProbeError::PolicyConfig)
        );
    }

    #[test]
    fn registered_provider_ids_projects_only_ids() {
        let mut providers = valid_providers();
        providers["data"].as_array_mut().unwrap().push(json!({
            "id": "p0_denied_v6",
            "baseUrl": "http://[::1]:18084/v1",
            "settings": {"type": "customGateway", "auth": {"mode": "environmentVariable", "envKey": "KAYA_CODEX_P0_GATEWAY_TOKEN"}}
        }));
        let ids = registered_provider_ids(&providers).unwrap();
        assert_eq!(
            ids,
            vec!["p0_fixture".to_string(), "p0_denied_v6".to_string()]
        );
        // 缺 id / 非字符串 id / 缺 data 一律 fail-closed。
        for broken in [
            json!({"data": [{"baseUrl": "http://127.0.0.1/v1"}]}),
            json!({"data": [{"id": 7}]}),
            json!({"defaultProviderId": "p0_fixture"}),
        ] {
            assert_eq!(
                registered_provider_ids(&broken),
                Err(ProbeError::PolicyConfig)
            );
        }
    }
}
