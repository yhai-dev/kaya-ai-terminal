//! 后台 opt-in 的内存 operation 与精确配置目标；不恢复重启前意图。
use serde::Serialize;
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub(crate) struct CapturedInstallIntent {
    pub operation_id: String,
    pub agent_id: String,
    pub target_id: String,
    pub expected_revision: String,
}
impl CapturedInstallIntent {
    pub fn validate_current(
        &self,
        agent: &str,
        target: &str,
        revision: &str,
    ) -> Result<(), String> {
        if self.agent_id != agent || self.target_id != target {
            return Err("observation_target_changed".into());
        }
        if self.expected_revision != revision {
            return Err("observation_stale_revision".into());
        }
        Ok(())
    }
}
#[derive(Clone, Serialize, Debug)]
pub(crate) struct PostInstallResult {
    pub operation_id: String,
    pub target_id: Option<String>,
    pub success: bool,
    pub reason_code: Option<String>,
}
#[derive(Default)]
pub(crate) struct PostInstallTracker {
    operations: HashMap<String, String>,
    results: HashMap<String, PostInstallResult>,
}
impl PostInstallTracker {
    pub fn begin(&mut self, agent: &str, operation: &str) {
        self.operations.insert(agent.into(), operation.into());
        self.results.remove(agent);
    }
    pub fn is_current(&self, agent: &str, operation: &str) -> bool {
        self.operations
            .get(agent)
            .is_some_and(|current| current == operation)
    }
    pub fn record(&mut self, agent: &str, result: PostInstallResult) {
        if self.is_current(agent, &result.operation_id) {
            self.results.insert(agent.into(), result);
        }
    }
    pub fn for_target(&self, agent: &str, target: &str) -> Option<PostInstallResult> {
        self.results
            .get(agent)
            .filter(|result| !result.success || result.target_id.as_deref() == Some(target))
            .cloned()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn intent() -> CapturedInstallIntent {
        CapturedInstallIntent {
            operation_id: "op-1".into(),
            agent_id: "codex".into(),
            target_id: "original-root".into(),
            expected_revision: "7".into(),
        }
    }
    #[test]
    fn completion_cannot_follow_changed_config_root_or_later_revoke() {
        let intent = intent();
        assert!(intent
            .validate_current("codex", "original-root", "7")
            .is_ok());
        assert_eq!(
            intent
                .validate_current("codex", "new-root", "7")
                .unwrap_err(),
            "observation_target_changed"
        );
        assert_eq!(
            intent
                .validate_current("codex", "original-root", "8")
                .unwrap_err(),
            "observation_stale_revision"
        );
        assert!(intent
            .validate_current("claude-code", "original-root", "7")
            .is_err());
    }
    #[test]
    fn new_operation_clears_old_result_and_late_old_completion_cannot_return() {
        let mut tracker = PostInstallTracker::default();
        tracker.begin("codex", "op-1");
        let result = PostInstallResult {
            operation_id: "op-1".into(),
            target_id: Some("original-root".into()),
            success: true,
            reason_code: None,
        };
        tracker.record("codex", result.clone());
        assert!(tracker.for_target("codex", "original-root").is_some());
        assert!(tracker.for_target("codex", "other-root").is_none());
        tracker.begin("codex", "op-2");
        assert!(tracker.for_target("codex", "original-root").is_none());
        tracker.record("codex", result);
        assert!(tracker.for_target("codex", "original-root").is_none());
    }
}
