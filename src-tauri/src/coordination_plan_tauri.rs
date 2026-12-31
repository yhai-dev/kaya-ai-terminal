// 计划提议与批准本机壳层。批准来源由这里固定，不能由模型或前端冒充。
use kaya_core::coordination::adoption::{AdoptWorkInput, ConfirmDeviceReview};
use kaya_core::coordination::plan::{CoordinationPlan, PlanDraft};
use kaya_core::coordination::source::{
    Actor, ActorKind, ConsumeEventCommand, DecisionInput, DecisionKind, Disposition, Trust,
};
use kaya_core::coordination::work_store::store_plan::{ApprovePlanCommand, PlanApprovalReceipt};
use kaya_core::llm::state::LLMState;
use serde::Deserialize;
use tauri::State;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanListArgs {
    pub limit: usize,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanGetArgs {
    pub plan_id: String,
    pub revision: u64,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanProposeArgs {
    pub draft: PlanDraft,
    pub expected_writer_epoch: u64,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanApproveArgs {
    pub plan_id: String,
    pub revision: u64,
    pub plan_hash: String,
    pub expected_work_graph_revision: u64,
    pub expected_writer_epoch: u64,
    pub policy_version: String,
}

fn engine(state: &LLMState) -> Result<kaya_core::coordination::engine::CoordinationEngine, String> {
    state
        .coordination
        .clone()
        .ok_or_else(|| "coordination_unavailable".to_owned())
}

#[tauri::command]
pub async fn coordination_plan_list(
    args: PlanListArgs,
    state: State<'_, LLMState>,
) -> Result<Vec<CoordinationPlan>, String> {
    engine(&state)?
        .store()
        .plan_list(args.limit.min(100))
        .await
        .map_err(|error| error.code().to_owned())
}
#[tauri::command]
pub async fn coordination_plan_get(
    args: PlanGetArgs,
    state: State<'_, LLMState>,
) -> Result<Option<CoordinationPlan>, String> {
    engine(&state)?
        .store()
        .plan_get(args.plan_id, args.revision)
        .await
        .map_err(|error| error.code().to_owned())
}
#[tauri::command]
pub async fn coordination_plan_propose(
    args: PlanProposeArgs,
    state: State<'_, LLMState>,
) -> Result<CoordinationPlan, String> {
    engine(&state)?
        .store()
        .save_plan_draft(args.draft, args.expected_writer_epoch)
        .await
        .map_err(|error| error.code().to_owned())
}

#[tauri::command]
pub async fn coordination_plan_approve(
    args: PlanApproveArgs,
    state: State<'_, LLMState>,
    app: tauri::AppHandle,
) -> Result<PlanApprovalReceipt, String> {
    let engine = engine(&state)?;
    let plan = engine
        .store()
        .plan_get(args.plan_id.clone(), args.revision)
        .await
        .map_err(|error| error.code().to_owned())?
        .ok_or_else(|| "unknown_work_entity".to_owned())?;
    // 相同内容批准的重放使用同一事件身份和时间，不因请求到达时间改变指纹。
    let source_event = ConsumeEventCommand {
        source_id: format!("local-plan-approval:{}", engine.device_id()),
        source_event_id: format!("{}:{}:{}", args.plan_id, args.revision, args.plan_hash),
        cursor_sequence: None,
        thread_ids: vec![],
        actor: Actor {
            kind: ActorKind::User,
            id: Some("local_user".into()),
        },
        trust: Trust::AuthenticatedUser,
        payload_ref: format!("plan:{}:{}", args.plan_id, args.revision),
        observed_at: plan.created_at,
        disposition: Disposition::Accepted,
        decision: DecisionInput {
            kind: DecisionKind::Accept,
            reason_code: "local_plan_approval".into(),
            policy_version: args.policy_version.clone(),
            work_refs: plan
                .nodes
                .iter()
                .map(|node| node.work_item_id.clone())
                .collect(),
        },
        outbox: vec![],
    };
    let receipt = engine
        .store()
        .approve_plan(ApprovePlanCommand {
            owner_device_id: engine.device_id().to_owned(),
            plan_id: args.plan_id,
            revision: args.revision,
            plan_hash: args.plan_hash,
            expected_work_graph_revision: args.expected_work_graph_revision,
            expected_writer_epoch: args.expected_writer_epoch,
            policy_version: args.policy_version,
            source_event,
            approved_by: "local_user".into(),
        })
        .await
        .map_err(|error| error.code().to_owned())?;
    crate::coordination_scheduler_tauri::request_tick(app);
    Ok(receipt)
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum AdoptArgs {
    Observed(Box<AdoptWorkInput>),
    DeviceReview(ConfirmDeviceReview),
}

#[tauri::command]
pub async fn coordination_work_adopt(
    args: AdoptArgs,
    state: State<'_, LLMState>,
) -> Result<kaya_core::coordination::work_view::WorkItemView, String> {
    let engine = engine(&state)?;
    let id = match args {
        AdoptArgs::Observed(input) => {
            let id = input.work_item_id.clone();
            engine
                .adopt_work(*input, &state.agent_state_registry)
                .await
                .map_err(|error| error.code().to_owned())?;
            id
        }
        AdoptArgs::DeviceReview(input) => {
            let id = input.work_item_id.clone();
            engine
                .confirm_device_review(input)
                .await
                .map_err(|error| error.code().to_owned())?;
            id
        }
    };
    engine
        .work_view(&id)
        .await
        .map_err(|error| error.code().to_owned())?
        .ok_or_else(|| "unknown_work_entity".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn device_review_wire_accepts_only_explicit_record_identity() {
        let args = serde_json::json!({
            "work_item_id":"wi_1", "expected_revision":2, "expected_writer_epoch":1,
            "expected_owner_device_id":"old", "confirm_device_review":true
        });
        assert!(matches!(
            serde_json::from_value::<AdoptArgs>(args.clone()),
            Ok(AdoptArgs::DeviceReview(_))
        ));
        for key in ["target", "owner_device_id", "approved_by", "action_scope"] {
            let mut invalid = args.clone();
            invalid[key] = serde_json::json!("spoofed");
            assert!(serde_json::from_value::<AdoptArgs>(invalid).is_err());
        }
        for key in args.as_object().unwrap().keys() {
            let mut missing = args.clone();
            missing.as_object_mut().unwrap().remove(key);
            assert!(serde_json::from_value::<AdoptArgs>(missing).is_err());
        }
    }

    #[test]
    fn approval_wire_requires_exact_hash_and_rejects_actor_spoofing() {
        let valid = serde_json::json!({ "plan_id": "plan_1", "revision": 2, "plan_hash": "a".repeat(64), "expected_work_graph_revision": 7, "expected_writer_epoch": 3, "policy_version": "phase4-v1" });
        assert!(serde_json::from_value::<PlanApproveArgs>(valid.clone()).is_ok());
        for key in [
            "plan_hash",
            "expected_work_graph_revision",
            "expected_writer_epoch",
        ] {
            let mut missing = valid.clone();
            missing.as_object_mut().unwrap().remove(key);
            assert!(serde_json::from_value::<PlanApproveArgs>(missing).is_err());
        }
        let mut spoofed = valid.clone();
        spoofed["approved_by"] = serde_json::json!("local_user");
        assert!(serde_json::from_value::<PlanApproveArgs>(spoofed).is_err());
        let mut camel = valid;
        let object = camel.as_object_mut().unwrap();
        let value = object.remove("plan_hash").unwrap();
        object.insert("planHash".into(), value);
        assert!(serde_json::from_value::<PlanApproveArgs>(camel).is_err());
    }
}
