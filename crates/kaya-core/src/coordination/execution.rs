// 执行端占用权威(2026-11-02;spec §5)。
//
// ExecutionRegistry 由执行设备持有：本机、peer 派发与 observed 工作都在同一
// 原子检查—登记中仲裁实例与资源占用。home 只保存已确认 Claim 的投影，
// 不得在未获执行端确认时自行构造 held 占用。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::coordination::capabilities::stable_hash;
use crate::coordination::model::{clean_metadata, AgentInstanceKey};
use crate::coordination::source::valid_bounded_identifier;
use crate::coordination::work::{Assignment, WorkItem};

pub const MAX_RESOURCES: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReservationState {
    Prepared,
    Accepted,
    Denied,
    ReleaseRequested,
    Released,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimExecutionState {
    Reserved,
    Running,
    StopRequested,
    Stopping,
    Stopped,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimOccupancy {
    Held,
    Released,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseReason {
    CancelledBeforeDelivery,
    Completed,
    Failed,
    Stopped,
    Exited,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DenialCode {
    Busy,
    Denied,
}

impl DenialCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::Denied => "denied",
        }
    }
}

impl ReleaseReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CancelledBeforeDelivery => "cancelled_before_delivery",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::Exited => "exited",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceScope {
    /// 归一化后的命名资源：去空白、排序、去重。写范围归一在 Gate 中完成。
    pub resources: Vec<String>,
}

impl ResourceScope {
    pub fn new(resources: impl IntoIterator<Item = String>) -> Option<Self> {
        let mut normalized = resources
            .into_iter()
            .map(|resource| {
                let resource = resource.trim().to_owned();
                let resource = resource.trim_end_matches('/').to_owned();
                clean_metadata(&resource, 256).map(|value| value.trim_end_matches('/').to_owned())
            })
            .collect::<Option<Vec<_>>>()?;
        normalized.sort();
        normalized.dedup();
        if normalized.len() > MAX_RESOURCES {
            return None;
        }
        Some(Self {
            resources: normalized,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.resources.is_empty()
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        if self.is_empty() || other.is_empty() {
            return false;
        }
        if self
            .resources
            .iter()
            .chain(&other.resources)
            .any(|resource| resource == "*")
        {
            return true;
        }
        let left = self
            .resources
            .iter()
            .map(|value| resource_comparison_key(value))
            .collect::<Vec<_>>();
        let right = other
            .resources
            .iter()
            .map(|value| resource_comparison_key(value))
            .collect::<Vec<_>>();
        left.iter().any(|resource| {
            right.iter().any(|candidate| {
                resource == candidate
                    || resource
                        .strip_prefix(candidate.as_ref())
                        .is_some_and(|suffix| suffix.starts_with('/'))
                    || candidate
                        .strip_prefix(resource.as_ref())
                        .is_some_and(|suffix| suffix.starts_with('/'))
            })
        })
    }
}

fn resource_comparison_key(value: &str) -> std::borrow::Cow<'_, str> {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    if !value.starts_with("name:") {
        use unicode_casefold::UnicodeCaseFold;
        use unicode_normalization::UnicodeNormalization;
        // 不存在的尾段也可能在默认卷上指向同一文件。敏感卷保守少并行，
        // 不改原路径、wire指纹或用户声明范围；命名资源仍逐字比较。
        return std::borrow::Cow::Owned(
            resource_path_spelling(value)
                .nfkc()
                .flat_map(char::to_lowercase)
                .case_fold()
                .nfkc()
                .collect(),
        );
    }
    std::borrow::Cow::Borrowed(value)
}

/// 只统一资源路径的拼写；真实文件系统访问仍使用原生 PathBuf。
/// Windows canonicalize 的 verbatim 前缀与普通 drive / UNC 路径必须占用同一资源。
pub(super) fn resource_path_spelling(value: &str) -> String {
    let normalized = value.replace('\\', "/");
    if let Some(rest) = normalized.strip_prefix("//?/") {
        if rest
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("UNC/"))
        {
            return format!("//{}", &rest[4..]);
        }
        let bytes = rest.as_bytes();
        if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1..3] == *b":/" {
            return rest.to_owned();
        }
    }
    normalized
}

/// 预留身份指纹：只覆盖创建后不可变的输入。内容变化必须新建 Assignment 与
/// Reservation，不能原位换指纹。
pub fn request_fingerprint(
    assignment_id: &str,
    owner_device_id: &str,
    coordinator_epoch: u64,
    execution_device_id: &str,
    agent_instance: &AgentInstanceKey,
    resource_scope: &ResourceScope,
) -> String {
    stable_hash(&(
        assignment_id,
        owner_device_id,
        coordinator_epoch,
        execution_device_id,
        &agent_instance.device_id,
        &agent_instance.pane_id,
        &agent_instance.agent_id,
        &agent_instance.generation,
        &resource_scope.resources,
    ))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionReservation {
    pub reservation_id: String,
    pub assignment_id: String,
    pub owner_device_id: String,
    pub coordinator_epoch: u64,
    pub execution_device_id: String,
    pub agent_instance: AgentInstanceKey,
    pub resource_scope: ResourceScope,
    pub request_fingerprint: String,
    pub state: ReservationState,
    pub claim_id: Option<String>,
    pub execution_epoch: Option<u64>,
    pub claim_revision: Option<u64>,
    pub denial_code: Option<DenialCode>,
    pub revision: u64,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionClaim {
    pub claim_id: String,
    /// observed 工作没有 home 预留；只有执行端确认的派发 Claim 才有 reservation。
    pub reservation_id: Option<String>,
    pub current_assignment_id: String,
    pub coordinator_device_id: String,
    pub coordinator_epoch: u64,
    pub execution_device_id: String,
    pub execution_epoch: u64,
    pub agent_instance: AgentInstanceKey,
    pub resource_scope: ResourceScope,
    pub execution_state: ClaimExecutionState,
    pub occupancy: ClaimOccupancy,
    /// true = 执行端确认的 Claim；false = 尚未确认的远端 `execution_unknown`
    /// 投影，只用于对账，Gate 不得据此派发。
    pub confirmed: bool,
    pub release_reason: Option<ReleaseReason>,
    pub release_evidence_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub released_at: Option<DateTime<Utc>>,
    pub revision: u64,
}

impl ExecutionClaim {
    pub fn is_held(&self) -> bool {
        self.occupancy == ClaimOccupancy::Held
    }

    /// 未知写入不能再用原声明范围证明独立用户工作仍受限于该范围。
    /// 保留耐久请求的资源身份，只在冲突判定中保守扩大；已知只读空范围不占全局写域。
    pub fn blocks_scope(&self, requested: &ResourceScope) -> bool {
        self.resource_scope.overlaps(requested)
            || (self.execution_state == ClaimExecutionState::Unknown
                && !self.resource_scope.is_empty()
                && !requested.is_empty())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DispatchOutcome {
    pub assignment: Assignment,
    pub work_item: WorkItem,
    pub reservation: ExecutionReservation,
    pub claim: Option<ExecutionClaim>,
}

/// 执行端耐久受理记录。同一 reservation_id 与请求指纹重放只返回原结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionRequest {
    pub reservation_id: String,
    pub owner_device_id: String,
    pub coordinator_epoch: u64,
    pub assignment_id: String,
    pub agent_instance: AgentInstanceKey,
    pub resource_scope: ResourceScope,
    pub request_fingerprint: String,
    pub state: ReservationState,
    pub claim_id: Option<String>,
    pub execution_epoch: Option<u64>,
    pub claim_revision: Option<u64>,
    pub denial_code: Option<DenialCode>,
    pub received_at: DateTime<Utc>,
    pub revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptState {
    Accepted,
    Denied,
    Unknown,
}

/// 接收端对副作用 effect 的原子受理记录：只消除重复受理，不消除记录提交后
/// 的实际写入模糊窗口。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EffectReceipt {
    pub effect_id: String,
    pub owner_device_id: String,
    pub assignment_id: String,
    pub reservation_id: String,
    pub coordinator_epoch: u64,
    pub execution_device_id: String,
    pub execution_epoch: u64,
    pub claim_id: Option<String>,
    pub claim_revision: Option<u64>,
    pub agent_instance: AgentInstanceKey,
    pub request_fingerprint: String,
    pub state: ReceiptState,
    pub result_code: String,
    pub receipt_json: String,
    pub received_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionResponse {
    pub result_code: String,
    pub request: Option<ExecutionRequest>,
    pub claim: Option<ExecutionClaim>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_hash: Option<String>,
    #[serde(default)]
    pub durable: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExecutionReceiptOutcome {
    pub response: ExecutionResponse,
    pub duplicate: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseExecutionRequest {
    pub effect_id: String,
    pub owner_device_id: String,
    pub reservation_id: String,
    pub claim_id: String,
    pub reason: ReleaseReason,
    pub evidence_id: Option<String>,
    pub expected_revision: u64,
}

pub fn validate_resource_scope(scope: &ResourceScope) -> Option<&'static str> {
    if scope.resources.len() > MAX_RESOURCES
        || scope.resources.windows(2).any(|pair| pair[0] >= pair[1])
        || scope.resources.iter().any(|resource| {
            clean_metadata(resource, 256).as_deref() != Some(resource.as_str())
                || resource.ends_with('/')
        })
    {
        return Some("resource_scope");
    }
    None
}

pub fn validate_reservation(reservation: &ExecutionReservation) -> Option<&'static str> {
    if !valid_bounded_identifier(&reservation.reservation_id, 128)
        || !valid_bounded_identifier(&reservation.assignment_id, 128)
        || !valid_bounded_identifier(&reservation.owner_device_id, 128)
        || !valid_bounded_identifier(&reservation.execution_device_id, 128)
        || !reservation.agent_instance.has_required_identity()
        || reservation.revision == 0
    {
        return Some("execution_reservation");
    }
    if let Some(code) = validate_resource_scope(&reservation.resource_scope) {
        return Some(code);
    }
    if reservation.request_fingerprint.len() != 64
        || !reservation
            .request_fingerprint
            .chars()
            .all(|c| c.is_ascii_hexdigit())
    {
        return Some("reservation_fingerprint");
    }
    match reservation.state {
        ReservationState::Accepted => {
            if reservation.claim_id.is_none()
                || reservation.execution_epoch.is_none()
                || reservation.claim_revision.is_none()
                || reservation.denial_code.is_some()
            {
                return Some("reservation_state");
            }
        }
        ReservationState::Denied => {
            if reservation.denial_code.is_none()
                || reservation.claim_id.is_some()
                || reservation.execution_epoch.is_some()
                || reservation.claim_revision.is_some()
            {
                return Some("reservation_state");
            }
        }
        ReservationState::Prepared
        | ReservationState::ReleaseRequested
        | ReservationState::Released
        | ReservationState::Unknown => {
            if reservation.denial_code.is_some() {
                return Some("reservation_state");
            }
        }
    }
    None
}

pub fn validate_claim(claim: &ExecutionClaim) -> Option<&'static str> {
    if !valid_bounded_identifier(&claim.claim_id, 128)
        || claim
            .reservation_id
            .as_deref()
            .is_some_and(|value| !valid_bounded_identifier(value, 128))
        || !valid_bounded_identifier(&claim.current_assignment_id, 128)
        || !valid_bounded_identifier(&claim.coordinator_device_id, 128)
        || !valid_bounded_identifier(&claim.execution_device_id, 128)
        || !claim.agent_instance.has_required_identity()
        || claim.execution_epoch == 0
        || claim.revision == 0
    {
        return Some("execution_claim");
    }
    if let Some(code) = validate_resource_scope(&claim.resource_scope) {
        return Some(code);
    }
    match claim.occupancy {
        ClaimOccupancy::Held => {
            if claim.release_reason.is_some()
                || claim.released_at.is_some()
                || claim.release_evidence_id.is_some()
            {
                return Some("claim_occupancy");
            }
        }
        ClaimOccupancy::Released => {
            if claim.release_reason.is_none() || claim.released_at.is_none() {
                return Some("claim_occupancy");
            }
        }
    }
    None
}

pub fn validate_request(request: &ExecutionRequest) -> Option<&'static str> {
    if !valid_bounded_identifier(&request.reservation_id, 128)
        || !valid_bounded_identifier(&request.owner_device_id, 128)
        || !valid_bounded_identifier(&request.assignment_id, 128)
        || !request.agent_instance.has_required_identity()
        || request.coordinator_epoch == 0
        || request.revision == 0
    {
        return Some("execution_request");
    }
    if let Some(code) = validate_resource_scope(&request.resource_scope) {
        return Some(code);
    }
    if request.request_fingerprint.len() != 64
        || !request
            .request_fingerprint
            .chars()
            .all(|c| c.is_ascii_hexdigit())
    {
        return Some("request_fingerprint");
    }
    match request.state {
        ReservationState::Accepted => {
            if request.claim_id.is_none() || request.claim_revision.is_none() {
                return Some("request_state");
            }
        }
        ReservationState::Denied => {
            if request.denial_code.is_none() || request.claim_id.is_some() {
                return Some("request_state");
            }
        }
        ReservationState::Prepared
        | ReservationState::ReleaseRequested
        | ReservationState::Released
        | ReservationState::Unknown => {}
    }
    None
}

pub fn validate_release_request(request: &ReleaseExecutionRequest) -> Option<&'static str> {
    if !valid_bounded_identifier(&request.effect_id, 128)
        || !valid_bounded_identifier(&request.owner_device_id, 128)
        || !valid_bounded_identifier(&request.reservation_id, 128)
        || !valid_bounded_identifier(&request.claim_id, 128)
        || request.expected_revision == 0
        || request
            .evidence_id
            .as_deref()
            .is_some_and(|value| !valid_bounded_identifier(value, 128))
    {
        return Some("release_request");
    }
    None
}

pub fn validate_receipt(receipt: &EffectReceipt) -> Option<&'static str> {
    if !valid_bounded_identifier(&receipt.effect_id, 128)
        || !valid_bounded_identifier(&receipt.owner_device_id, 128)
        || !valid_bounded_identifier(&receipt.assignment_id, 128)
        || !valid_bounded_identifier(&receipt.reservation_id, 128)
        || receipt.result_code.is_empty()
        || receipt.result_code.len() > 64
        || receipt.receipt_json.len() > 16 * 1024
    {
        return Some("effect_receipt");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instance(generation: &str) -> AgentInstanceKey {
        AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-1".into(),
            agent_id: "claude-code".into(),
            generation: generation.into(),
            native_session_id: None,
        }
    }

    fn scope(resources: &[&str]) -> ResourceScope {
        ResourceScope::new(resources.iter().map(|value| (*value).to_owned())).expect("scope")
    }

    #[test]
    fn resource_scope_is_normalized_and_deduplicated() {
        let scope = scope(&[" repo/b/ ", "repo/a", "repo/a/"]);
        assert_eq!(scope.resources, vec!["repo/a", "repo/b"]);
    }

    #[test]
    fn fingerprint_changes_with_generation_but_not_with_blank_input() {
        let first = request_fingerprint(
            "as_1",
            "device-a",
            1,
            "device-a",
            &instance("g1"),
            &scope(&["repo/a"]),
        );
        let second = request_fingerprint(
            "as_1",
            "device-a",
            1,
            "device-a",
            &instance("g2"),
            &scope(&["repo/a"]),
        );
        assert_ne!(first, second);
        let repeated = request_fingerprint(
            "as_1",
            "device-a",
            1,
            "device-a",
            &instance("g1"),
            &scope(&["repo/a"]),
        );
        assert_eq!(first, repeated);
    }

    #[test]
    fn scope_overlap_is_symmetric() {
        let left = scope(&["repo/a", "repo/b"]);
        let right = scope(&["repo/b"]);
        assert!(left.overlaps(&right));
        assert!(right.overlaps(&left));
        assert!(!scope(&["repo/c"]).overlaps(&left));
        assert!(scope(&["repo/a/child"]).overlaps(&scope(&["repo/a"])));
        assert!(!scope(&["repo/ab"]).overlaps(&scope(&["repo/a"])));
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn windows_paths_share_resource_occupancy_without_rewriting_identity() {
        for (original, projected) in [
            (r"\\?\C:\Repo", "C:/Repo/NewFile"),
            ("//?/C:/Repo", "C:/Repo/NewFile"),
            (r"\\?\UNC\server\share\Repo", "//server/share/Repo/NewFile"),
            (r"\\server\share\Repo", "//server/share/Repo/NewFile"),
            (r"\\?\c:\RePo\Café", "C:/repo/Cafe\u{301}/NewFile"),
        ] {
            let observed = scope(&[original]);
            let managed = scope(&[projected]);
            assert!(observed.overlaps(&managed), "{original} vs {projected}");
            assert!(managed.overlaps(&observed));
            assert_eq!(observed.resources, vec![original.to_owned()]);
        }
        assert!(!scope(&["//server/share-a/Repo"]).overlaps(&scope(&["//server/share-b/Repo"])));
        assert!(!scope(&["name://?/C:/Repo"]).overlaps(&scope(&["name:C:/Repo"])));
        assert_ne!(
            request_fingerprint(
                "as_1",
                "device-a",
                1,
                "device-a",
                &instance("g1"),
                &scope(&["//?/C:/Repo"])
            ),
            request_fingerprint(
                "as_1",
                "device-a",
                1,
                "device-a",
                &instance("g1"),
                &scope(&["C:/Repo"])
            )
        );
    }

    #[test]
    fn released_claim_requires_reason_and_time() {
        let mut claim = ExecutionClaim {
            claim_id: "clm_1".into(),
            reservation_id: Some("rsv_1".into()),
            current_assignment_id: "as_1".into(),
            coordinator_device_id: "device-a".into(),
            coordinator_epoch: 1,
            execution_device_id: "device-a".into(),
            execution_epoch: 1,
            agent_instance: instance("g1"),
            resource_scope: scope(&[]),
            execution_state: ClaimExecutionState::Stopped,
            occupancy: ClaimOccupancy::Released,
            confirmed: true,
            release_reason: None,
            release_evidence_id: None,
            created_at: Utc::now(),
            released_at: None,
            revision: 2,
        };
        assert_eq!(validate_claim(&claim), Some("claim_occupancy"));
        claim.release_reason = Some(ReleaseReason::Stopped);
        claim.released_at = Some(Utc::now());
        assert_eq!(validate_claim(&claim), None);
    }

    #[test]
    fn denied_reservation_never_carries_a_claim() {
        let mut reservation = ExecutionReservation {
            reservation_id: "rsv_1".into(),
            assignment_id: "as_1".into(),
            owner_device_id: "device-a".into(),
            coordinator_epoch: 1,
            execution_device_id: "device-a".into(),
            agent_instance: instance("g1"),
            resource_scope: scope(&[]),
            request_fingerprint: request_fingerprint(
                "as_1",
                "device-a",
                1,
                "device-a",
                &instance("g1"),
                &scope(&[]),
            ),
            state: ReservationState::Denied,
            claim_id: None,
            execution_epoch: None,
            claim_revision: None,
            denial_code: Some(DenialCode::Busy),
            revision: 1,
            created_at: Utc::now(),
        };
        assert_eq!(validate_reservation(&reservation), None);
        reservation.claim_id = Some("clm_1".into());
        assert_eq!(
            validate_reservation(&reservation),
            Some("reservation_state")
        );
    }
}
