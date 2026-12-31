use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::ProbeError;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WireProtocol {
    Responses,
    ChatCompletions,
    Anthropic,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteIdentity {
    pub provider_id: String,
    pub model_id: String,
    pub protocol: WireProtocol,
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn requires_new_thread(from: &RouteIdentity, to: &RouteIdentity) -> bool {
    from.provider_id != to.provider_id || from.protocol != to.protocol
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn verify_child_route(
    bound: &RouteIdentity,
    requested: &RouteIdentity,
) -> Result<(), ProbeError> {
    if bound == requested {
        Ok(())
    } else {
        Err(ProbeError::ChildRouteMismatch)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReasoningReplay {
    NotReasoning,
    Encrypted,
    ServerReferenced,
    Incomplete,
}

pub(crate) fn reasoning_replay(item: &Value) -> ReasoningReplay {
    if item.get("type").and_then(Value::as_str) != Some("reasoning") {
        return ReasoningReplay::NotReasoning;
    }
    let nonempty = |key| {
        item.get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    };
    if nonempty("encrypted_content") {
        ReasoningReplay::Encrypted
    } else if nonempty("id") {
        ReasoningReplay::ServerReferenced
    } else {
        ReasoningReplay::Incomplete
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn route(provider_id: &str, model_id: &str, protocol: WireProtocol) -> RouteIdentity {
        RouteIdentity {
            provider_id: provider_id.into(),
            model_id: model_id.into(),
            protocol,
        }
    }

    #[test]
    fn provider_change_requires_new_thread() {
        let a = route("fixture-a", "model-a", WireProtocol::Responses);
        let b = route("fixture-b", "model-b", WireProtocol::Responses);
        assert!(requires_new_thread(&a, &b));
        assert!(verify_child_route(&a, &b).is_err());

        let same_model = route("fixture-b", "model-a", WireProtocol::Responses);
        assert!(requires_new_thread(&a, &same_model));
        assert!(verify_child_route(&a, &same_model).is_err());
    }

    #[test]
    fn protocol_change_requires_new_thread() {
        let a = route("fixture-a", "model-a", WireProtocol::Responses);
        for protocol in [WireProtocol::ChatCompletions, WireProtocol::Anthropic] {
            let b = route("fixture-a", "model-a", protocol);
            assert!(requires_new_thread(&a, &b));
            assert!(verify_child_route(&a, &b).is_err());
        }
    }

    #[test]
    fn model_change_only_rejects_child_route() {
        let a = route("fixture-a", "model-a", WireProtocol::Responses);
        let b = route("fixture-a", "model-b", WireProtocol::Responses);
        assert!(!requires_new_thread(&a, &b));
        assert_eq!(
            verify_child_route(&a, &b)
                .err()
                .as_ref()
                .map(ProbeError::code),
            Some("child_route_mismatch")
        );
    }

    #[test]
    fn identical_routes_keep_main_thread_and_match_child_binding() {
        let a = route("fixture-a", "model-a", WireProtocol::Responses);
        let b = route("fixture-a", "model-a", WireProtocol::Responses);
        assert!(!requires_new_thread(&a, &b));
        assert_eq!(verify_child_route(&a, &b), Ok(()));
    }

    #[test]
    fn null_encrypted_reasoning_stays_server_referenced() {
        let item = serde_json::json!({
            "type": "reasoning", "id": "rs_fixture", "encrypted_content": null
        });
        let before = item.clone();
        assert_eq!(reasoning_replay(&item), ReasoningReplay::ServerReferenced);
        assert!(item == before);
    }

    #[test]
    fn encrypted_reasoning_takes_precedence_over_id() {
        for id in ["", "rs_fixture"] {
            let item = json!({"type": "reasoning", "id": id, "encrypted_content": "opaque"});
            let before = item.clone();
            assert_eq!(reasoning_replay(&item), ReasoningReplay::Encrypted);
            assert!(item == before, "reasoning_replay_mutated_input");
        }
    }

    #[test]
    fn reasoning_with_only_a_nonempty_id_is_server_referenced() {
        for item in [
            json!({"type": "reasoning", "id": "rs_fixture"}),
            json!({"type": "reasoning", "id": "rs_fixture", "encrypted_content": ""}),
            json!({"type": "reasoning", "id": "rs_fixture", "encrypted_content": 1}),
        ] {
            assert_eq!(reasoning_replay(&item), ReasoningReplay::ServerReferenced);
        }
    }

    #[test]
    fn reasoning_without_usable_encryption_or_id_is_incomplete() {
        for item in [
            json!({"type": "reasoning"}),
            json!({"type": "reasoning", "id": "", "encrypted_content": ""}),
            json!({"type": "reasoning", "id": 1, "encrypted_content": false}),
        ] {
            assert_eq!(reasoning_replay(&item), ReasoningReplay::Incomplete);
        }
    }

    #[test]
    fn non_reasoning_items_remain_non_reasoning() {
        for item in [
            json!(null),
            json!({"id": "rs_fixture", "encrypted_content": "opaque"}),
            json!({"type": "message", "encrypted_content": "opaque"}),
        ] {
            assert_eq!(reasoning_replay(&item), ReasoningReplay::NotReasoning);
        }
    }
}
