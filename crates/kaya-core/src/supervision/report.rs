//! 监督模型只提供建议字段。本机为报告加上可信的归属和有效期。
use crate::llm::scrub::{scrub_text, ScrubLevel};
use serde::{Deserialize, Serialize};

const MAX_REPORT_BYTES: usize = 4096;
const MAX_FIELD_BYTES: usize = 384;
const MAX_FACTS: usize = 6;

#[derive(Clone, Serialize)]
pub struct SupervisorReport {
    pub instance_ref: String,
    pub task_revision: String,
    pub observation_revision: String,
    pub expires_at_ms: u64,
    #[serde(flatten)]
    pub details: ReportDetails,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReportDetails {
    pub facts: Vec<String>,
    pub inference: Option<String>,
    pub blocker: Option<String>,
    pub next_step: Option<String>,
    pub user_action: Option<String>,
}

fn guard_field(text: &mut String) -> Option<()> {
    if text.trim().is_empty() || text.len() > MAX_FIELD_BYTES || text.chars().any(char::is_control)
    {
        return None;
    }
    *text = scrub_text(text, ScrubLevel::Strict).text;
    (text.len() <= MAX_FIELD_BYTES).then_some(())
}

fn strip_single_json_fence(text: &str) -> &str {
    let trimmed = text.trim();
    if trimmed.starts_with("```") && trimmed.ends_with("```") && trimmed.len() >= 6 {
        if let Some(nl) = trimmed.find('\n') {
            let header = trimmed[3..nl].trim();
            if header.is_empty() || header.eq_ignore_ascii_case("json") {
                let inner = trimmed[nl + 1..trimmed.len() - 3].trim();
                if !inner.contains("```") {
                    return inner;
                }
            }
        }
    }
    trimmed
}

impl ReportDetails {
    pub fn parse(text: &str) -> Option<Self> {
        if text.len() > MAX_REPORT_BYTES {
            return None;
        }
        let candidate = strip_single_json_fence(text);
        // Option 的缺省行为会收下缺键的对象，先要求完整的固定形状。
        let mut report: Self = serde_json::from_str(candidate).ok()?;
        if serde_json::from_str::<serde_json::Value>(candidate)
            .ok()?
            .as_object()?
            .len()
            != 5
            || report.facts.len() > MAX_FACTS
        {
            return None;
        }
        for field in report.facts.iter_mut().chain(
            [
                report.inference.as_mut(),
                report.blocker.as_mut(),
                report.next_step.as_mut(),
                report.user_action.as_mut(),
            ]
            .into_iter()
            .flatten(),
        ) {
            guard_field(field)?;
        }
        Some(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_requires_closed_shape_and_guards_all_text() {
        let valid = r#"{"facts":["waiting"],"inference":null,"blocker":"key: sk-proj-0123456789abcdefghijklmnopqrstuvwxyz","next_step":null,"user_action":null}"#;
        let report = ReportDetails::parse(valid).unwrap();
        assert!(!report.blocker.unwrap().contains("sk-proj-"));
        assert!(ReportDetails::parse(r#"{"facts":[]}"#).is_none());
        assert!(ReportDetails::parse(&valid.replace("next_step", "execute")).is_none());
        assert!(ReportDetails::parse(&valid.replace("waiting", &"x".repeat(385))).is_none());
        assert!(ReportDetails::parse(&valid.replace("waiting", r#"waiting\u001b"#)).is_none());
        assert!(ReportDetails::parse(&valid.replace(
            r#""facts":["waiting"]"#,
            r#""facts":[],"facts":["waiting"]"#
        ))
        .is_none());
    }

    #[test]
    fn report_accepts_single_json_fence_and_rejects_prose_or_nested_fences() {
        let valid = r#"{"facts":["waiting"],"inference":"ready","blocker":"key: sk-proj-0123456789abcdefghijklmnopqrstuvwxyz","next_step":null,"user_action":null}"#;
        let fenced_json = format!("```json\n{valid}\n```");
        let parsed = ReportDetails::parse(&fenced_json).unwrap();
        assert_eq!(parsed.inference.as_deref(), Some("ready"));
        assert!(!parsed.blocker.unwrap().contains("sk-proj-"));

        let fenced_bare = format!("  ```\n{valid}\n```  ");
        assert!(ReportDetails::parse(&fenced_bare).is_some());

        let with_prose = format!("Here is the report:\n```json\n{valid}\n```");
        assert!(ReportDetails::parse(&with_prose).is_none());

        let nested = format!("```json\n```json\n{valid}\n```\n```");
        assert!(ReportDetails::parse(&nested).is_none());

        let oversized = format!("```json\n{}\n```", " ".repeat(MAX_REPORT_BYTES));
        assert!(ReportDetails::parse(&oversized).is_none());
    }
}
