// 协调只读出口按固定结构区分身份/hash与自由文本。不得用字段名全局豁免，
// 动态配置键、摘要、路径和将来未知字段都保留 Strict scrub。
use crate::llm::scrub::{scrub_text, ScrubLevel};
use serde_json::Value;

#[derive(Clone, Copy)]
pub(crate) enum Shape {
    Free,
    Id,
    Generation,
    Hash,
    WorkList,
    WorkEnvelope,
    Work,
    Assignment,
    Claim,
    Mandate,
    InstanceKey,
    Instance,
    ProjectEnvelope,
    Project,
    RelationsEnvelope,
    Relation,
    CapabilityEnvelope,
    EffectiveSet,
    EffectiveCapability,
    Definition,
    CapabilitySource,
    Fact,
    Declared,
    FactFields,
    Profiles,
    Drift,
}

pub(crate) fn identifier(value: &str) -> String {
    if crate::coordination::plan::valid_id(value) {
        value.to_owned()
    } else {
        scrub_text(value, ScrubLevel::Strict).text
    }
}

pub(crate) fn generation(value: &str) -> String {
    if crate::coordination::model::valid_instance_generation(value) {
        value.to_owned()
    } else {
        scrub_text(value, ScrubLevel::Strict).text
    }
}

pub(crate) fn scrub_projection(value: &mut Value, shape: Shape) {
    match value {
        Value::String(text) => {
            let preserve = match shape {
                Shape::Id => crate::coordination::plan::valid_id(text),
                Shape::Generation => crate::coordination::model::valid_instance_generation(text),
                Shape::Hash => crate::coordination::plan::valid_hash(text),
                _ => false,
            };
            if !preserve {
                *text = scrub_text(text, ScrubLevel::Strict).text;
            }
        }
        Value::Array(values) => {
            for value in values {
                scrub_projection(value, shape);
            }
        }
        Value::Object(values) => {
            let original = std::mem::take(values);
            for (key, mut value) in original {
                scrub_projection(&mut value, child_shape(shape, &key));
                // fields/profiles含来自配置的动态key；即使未来添加自由字典也不漏。
                values.insert(scrub_text(&key, ScrubLevel::Strict).text, value);
            }
        }
        _ => {}
    }
}

fn child_shape(parent: Shape, key: &str) -> Shape {
    use Shape::*;
    match (parent, key) {
        (WorkList, "items") => Work,
        (WorkList, "policy_version") => Hash,
        (WorkEnvelope, "item") => Work,
        (
            Work,
            "work_item_id" | "owner_device_id" | "project_id" | "current_acceptance_id" | "plan_id",
        ) => Id,
        (Work, "plan_hash") => Hash,
        (Work, "assignment") => Assignment,
        (Work, "claim") => Claim,
        (Work, "mandate") => Mandate,
        (Assignment, "assignment_id" | "recovery_of" | "claim_id") => Id,
        (Assignment, "agent_instance") => InstanceKey,
        (Claim, "claim_id" | "execution_device_id") => Id,
        (Mandate, "project_scope" | "mandate_id" | "plan_id") => Id,
        (Mandate, "policy_version" | "approved_plan_hash") => Hash,
        (InstanceKey, "device_id" | "pane_id" | "agent_id" | "native_session_id") => Id,
        (InstanceKey, "generation") => Generation,
        (Instance, "instance") => InstanceKey,
        (Instance, "tab_id" | "agent_id" | "project_id") => Id,
        (
            Instance,
            "current_task"
            | "declared_model"
            | "expected_model"
            | "actual_model"
            | "declared_thinking"
            | "actual_thinking"
            | "declared_permission"
            | "actual_permission",
        ) => Fact,
        (Instance, "config_drift") => Drift,
        (ProjectEnvelope | RelationsEnvelope, "project") => Project,
        (ProjectEnvelope | RelationsEnvelope, "instances") => Instance,
        (RelationsEnvelope, "relations") => Relation,
        (Project, "project_id" | "device_id" | "parent_id") => Id,
        (Relation, "from_project" | "to_project") => Id,
        (CapabilityEnvelope, "effective") => EffectiveSet,
        (CapabilityEnvelope, "declared") => Declared,
        (CapabilityEnvelope, "config_drift") => Drift,
        (EffectiveSet, "agent_instance_key") => InstanceKey,
        (
            EffectiveSet,
            "definition_revision"
            | "model_fact_revision"
            | "permission_fact_revision"
            | "health_fact_revision",
        ) => Hash,
        (EffectiveSet, "capabilities") => EffectiveCapability,
        (EffectiveCapability, "definition") => Definition,
        (Definition, "definition_id" | "agent_id" | "project_id") => Id,
        (Definition, "source") => CapabilitySource,
        (CapabilitySource, "root_id") => Id,
        (CapabilitySource, "content_hash") => Hash,
        (Fact, "generation") => Generation,
        (Declared, "fields") => FactFields,
        (Declared, "profiles") => Profiles,
        (FactFields, _) => Fact,
        (Profiles, _) => FactFields,
        (Drift, "declared" | "expected" | "actual") => Fact,
        _ => Free,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn generated_ids_and_hashes_survive_only_their_typed_slots() {
        let id = "wi_1234567890abcdef1234567890abcdef";
        let hash = "0123456789abcdef".repeat(4);
        let secret = format!("sk-{}", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6");
        let mut value = json!({"items":[{
            "work_item_id":id, "project_id":"prj_1234567890abcdef1234567890abcdef",
            "goal_summary":format!("credential {secret}"),
            "mandate":{"policy_version":hash},
            "unknown_config":{"policy_version":hash,"work_item_id":id},
            "assignment":{"assignment_id":"as_1234567890abcdef1234567890abcdef", "agent_instance":{
                "device_id":"01JAA9Z3W4BEXKD8H7S6F5N2MQ", "pane_id":"tab_1234567890abcdef1234567890abcdef",
                "agent_id":"claude-code", "generation":"42:1700000000000", "native_session_id":secret
            }}
        }]});
        scrub_projection(&mut value, Shape::WorkList);
        let work = &value["items"][0];
        assert_eq!(work["work_item_id"], id);
        assert_eq!(work["mandate"]["policy_version"], hash);
        assert_eq!(
            work["assignment"]["agent_instance"]["device_id"],
            "01JAA9Z3W4BEXKD8H7S6F5N2MQ"
        );
        assert_ne!(work["unknown_config"]["policy_version"], hash);
        assert_ne!(work["unknown_config"]["work_item_id"], id);
        assert!(!value.to_string().contains(&secret));
        let mut injected = json!({"work_item_id":secret});
        scrub_projection(&mut injected, Shape::Work);
        assert_ne!(injected["work_item_id"], secret);
    }

    #[test]
    fn config_facts_paths_and_dynamic_keys_remain_strict() {
        let secret = "sk-a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6";
        let hash = "0123456789abcdef".repeat(4);
        let mut value = json!({"effective":{
            "definition_revision":hash, "capabilities":[{"definition":{
                "definition_id":"cap_1234567890abcdef1234567890abcdef",
                "name":secret, "source":{"relative_path":format!("/tmp/{secret}/config"),"content_hash":hash}
            }}]
        }, "declared":{"fields":{secret:{"value":secret,"generation":"42:1"}},
            "profiles":{"user":{"policy_version":{"value":hash}}}}});
        scrub_projection(&mut value, Shape::CapabilityEnvelope);
        assert_eq!(value["effective"]["definition_revision"], hash);
        assert_eq!(
            value["effective"]["capabilities"][0]["definition"]["source"]["content_hash"],
            hash
        );
        assert_eq!(
            value["effective"]["capabilities"][0]["definition"]["definition_id"],
            "cap_1234567890abcdef1234567890abcdef"
        );
        assert_ne!(
            value["declared"]["profiles"]["user"]["policy_version"]["value"],
            hash
        );
        assert!(!value.to_string().contains(secret));
    }

    #[test]
    fn native_generation_survives_only_known_instance_and_fact_slots() {
        let generation = "70885:1880820373520547";
        let mut value = json!({"instance":{"device_id":"device-a","pane_id":"pane-1",
            "agent_id":"claude-code","generation":generation,"native_session_id":null},
            "actual_model":{"generation":generation,"value":"local","source":"native"},
            "unknown_config":{"generation":generation},"current_task":{"value":generation}});
        scrub_projection(&mut value, Shape::Instance);
        assert_eq!(value["instance"]["generation"], generation);
        assert_eq!(value["actual_model"]["generation"], generation);
        assert_ne!(value["unknown_config"]["generation"], generation);
        assert_ne!(value["current_task"]["value"], generation);
    }
}
