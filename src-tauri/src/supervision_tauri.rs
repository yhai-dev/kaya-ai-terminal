//! 本机 Coding 会话的只读实例监督。模型输出只进入有界报告队列。
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Weak,
    },
    time::Duration,
};

use kaya_core::{
    agents::{catalog::Catalog, instance::InstanceIdentity, observation::feed::ObservationEvent},
    chat_runtime::codex_host::{
        CodexRuntimeHost, ScopedSupervisorContext, SupervisorCodexRoute, SupervisorCodexTurn,
        SupervisorPermit,
    },
    gateway::{
        consumer_capability::{ConsumerGrantRequest, ConsumerKind},
        state::SupervisorContextProof,
        supervisor_budget::{monotonic_ms, SupervisorBudget, SupervisorBudgetLimits},
    },
    llm::{
        locale::Locale,
        scrub::{scrub_text, ScrubLevel},
        state::LLMState,
    },
    supervision::{
        report::{ReportDetails, SupervisorReport},
        RelationStatus, SupervisorJob, SupervisorRelation, SupervisorTarget,
    },
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::{Emitter, Manager};
use uuid::Uuid;

use crate::{
    agent_observation_commands::{feed::FeedInstance, AgentObservationState},
    auth_tauri::AuthState,
    codex_runtime_tauri::{CodexRuntimeState, ResolvedCodexRoute},
    gateway_tauri::GatewayTauriState,
    pty_tauri::PtyState,
    supervision_observation::{
        anchor_target, exact_row, facts_match_consumed_frame, Facts, FollowSelection,
        LocalObservationFrame, SupervisionObservation,
    },
};

const REPORT_LIFETIME_MS: u64 = 120_000;
const REPORT_LIMIT: usize = 16;
const REPORT_CONTEXT_LIMIT: usize = 8192;
const TASK_BYTES: usize = 4096;
const STALE: &str = "supervision_stale";
const UNAVAILABLE: &str = "supervision_unavailable";
const NO_BUDGET_PROOF: &str = "supervision_budget_unavailable";
const UPDATED: &str = "supervision:updated";

/// #9：强身份校验后才信任 `AgentInstanceState.cwd` 作为监督记忆的项目归属依据。
/// 要求实例 `agent_id`、`observed_instance_generation`、`screen_writer_epoch` 与实时 PTY 锚点
/// （`session_id` / `writer_registration`）全部匹配 `SupervisorTarget`，且实例未退出、cwd 非空。
fn verified_strong_instance_cwd(
    entry: &kaya_core::agents::state_registry::AgentInstanceState,
    target: &SupervisorTarget,
    live_pty: &crate::pty_tauri::PtyObservationIdentity,
) -> Option<String> {
    if entry.agent_id != target.agent_id {
        return None;
    }
    if entry.observed_instance_generation.as_deref() != Some(target.cli_generation.as_str()) {
        return None;
    }
    if entry.screen_writer_epoch.as_deref() != Some(target.writer_registration.as_str()) {
        return None;
    }
    if live_pty.session_id != target.pty_session_id
        || live_pty.writer_registration != target.writer_registration
    {
        return None;
    }
    if entry.state == kaya_core::agents::state_registry::AgentRunState::Exited {
        return None;
    }
    entry
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn sample_verified_target_cwd<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    target: &SupervisorTarget,
    row: &FeedInstance,
) -> Option<String> {
    let anchor = row.anchor.as_ref()?;
    if anchor.pane_id != target.pane_id
        || anchor.agent_id != target.agent_id
        || anchor.generation != target.cli_generation
    {
        return None;
    }
    let llm = app.try_state::<LLMState>()?;
    let entry = kaya_core::agents::state_registry::entry_snapshot(
        &llm.agent_state_registry,
        &target.pane_id,
    )?;
    verified_strong_instance_cwd(&entry, target, &anchor.pty)
}

struct SupervisorModelReport {
    details: ReportDetails,
    facts: SupervisorFacts,
}

struct Authorization {
    relation: SupervisorRelation,
    target: SupervisorTarget,
    cli_process: InstanceIdentity,
    owner_generation: u64,
    coding_revision: u64,
    route: ResolvedCodexRoute,
    context_upper: u64,
    budget: Arc<SupervisorBudget>,
    locale: Locale,
    task: String,
}

impl Authorization {
    fn matches_process(&self, row: &FeedInstance) -> bool {
        row.cli_process().verified() == Some(self.cli_process)
    }
}

struct JobPermit {
    state: Arc<SupervisionState>,
    app: tauri::AppHandle,
    auth: Arc<Authorization>,
    job: Arc<SupervisorJob>,
    facts: SupervisorFacts,
    last_reject_contended: AtomicBool,
}

enum GateOutcome<Out> {
    Committed(Out),
    Contended,
    Denied,
}

impl SupervisorPermit for JobPermit {
    fn is_current(&self) -> bool {
        self.with_current(&mut || {})
    }

    fn with_current(&self, send: &mut dyn FnMut()) -> bool {
        self.last_reject_contended.store(false, Ordering::Release);
        if *self.job.cancel.borrow()
            || self
                .state
                .observation
                .store
                .validate_job(&self.job, monotonic_ms())
                .is_err()
        {
            return false;
        }
        let mut current = self.state.current.lock();
        match self.state.with_authorization_gate_status(
            &self.app,
            &mut current,
            &self.auth,
            |_, row| {
                observation_facts(row).as_ref() == Some(&self.facts)
                    && self
                        .state
                        .observation
                        .store
                        .with_current_job(&self.job, monotonic_ms(), send)
                        .is_ok()
            },
        ) {
            GateOutcome::Committed(ok) => ok,
            GateOutcome::Contended => {
                self.last_reject_contended.store(true, Ordering::Release);
                false
            }
            GateOutcome::Denied => false,
        }
    }

    fn is_inflight_authorized(&self) -> bool {
        let current = self.state.current.lock();
        self.state.fast_auth_valid(&self.app, &current, &self.auth)
            && !*self.job.cancel.borrow()
            && self
                .state
                .observation
                .store
                .validate_job(&self.job, monotonic_ms())
                .is_ok()
    }

    fn is_transient_contention(&self) -> bool {
        self.last_reject_contended.load(Ordering::Acquire) && self.is_inflight_authorized()
    }
}

struct ReceivedReport {
    id: Uuid,
    chat_reservation: Option<Weak<Uuid>>,
    relation_id: String,
    reconcile_epoch: u64,
    claim_seq: u64,
    publication: SupervisorReport,
    expires_ms: u64,
    used_in_chat: bool,
}

impl ReceivedReport {
    fn is_reserved(&self) -> bool {
        self.chat_reservation
            .as_ref()
            .is_some_and(|owner| owner.strong_count() > 0)
    }

    fn revision(&self) -> Option<u64> {
        self.publication.observation_revision.parse().ok()
    }
}

#[derive(Default)]
struct Current {
    session: Option<String>,
    owner_generation: u64,
    authorizations: HashMap<String, Arc<Authorization>>,
    failures: HashMap<String, &'static str>,
    reports: VecDeque<ReceivedReport>,
    display_revision: u64,
}

#[derive(Clone, Serialize)]
struct SupervisionUpdate {
    display_revision: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    invalidated_report_refs: Vec<String>,
}

impl Current {
    fn insert_report(&mut self, report: ReceivedReport, evict: Option<usize>) -> SupervisionUpdate {
        self.failures.remove(&report.relation_id);
        self.reports.push_back(report);
        let invalidated = evict
            .and_then(|index| self.reports.remove(index))
            .map(|report| report.publication.instance_ref)
            .into_iter()
            .collect();
        self.update_notice(invalidated)
    }

    fn update_notice(&mut self, mut invalidated_report_refs: Vec<String>) -> SupervisionUpdate {
        if !invalidated_report_refs.is_empty() {
            invalidated_report_refs.sort_unstable();
            invalidated_report_refs.dedup();
            self.display_revision = self.display_revision.saturating_add(1);
        }
        SupervisionUpdate {
            display_revision: self.display_revision.to_string(),
            invalidated_report_refs,
        }
    }
}

fn retain_reports(
    reports: &mut VecDeque<ReceivedReport>,
    mut keep: impl FnMut(&ReceivedReport) -> bool,
) -> Vec<String> {
    let mut invalidated = Vec::new();
    reports.retain(|report| {
        if keep(report) {
            true
        } else {
            invalidated.push(report.publication.instance_ref.clone());
            false
        }
    });
    invalidated
}

pub(crate) struct SupervisionState {
    observation: SupervisionObservation,
    current: Mutex<Current>,
    catalog: Catalog,
    home: PathBuf,
    host: Arc<CodexRuntimeHost>,
    consumed_revision: AtomicU64,
    snapshot_report_deferred: AtomicBool,
}

impl SupervisionState {
    pub(crate) fn open(home: &Path, host: Arc<CodexRuntimeHost>) -> Result<Arc<Self>, String> {
        let observation = SupervisionObservation::open(home.join(".kaya").join("supervision.json"))
            .map_err(|_| UNAVAILABLE.to_owned())?;
        let _ = observation.prune_disabled_or_overflow();
        Ok(Arc::new(Self {
            observation,
            current: Mutex::default(),
            catalog: kaya_core::agents::catalog::load_catalog(),
            home: home.into(),
            host,
            consumed_revision: AtomicU64::new(0),
            snapshot_report_deferred: AtomicBool::new(false),
        }))
    }

    #[cfg(feature = "isolated-test")]
    pub(crate) fn active_authorization_count(&self) -> usize {
        self.current.lock().authorizations.len()
    }

    fn available<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Result<Arc<Self>, String> {
        app.try_state::<Arc<Self>>()
            .map(|state| state.inner().clone())
            .ok_or_else(|| UNAVAILABLE.to_owned())
    }

    pub(crate) fn authorized_panes(&self) -> HashSet<String> {
        self.current
            .lock()
            .authorizations
            .values()
            .map(|auth| auth.target.pane_id.clone())
            .collect()
    }

    fn observe(&self, frame: &LocalObservationFrame) -> Option<SupervisionUpdate> {
        let now = monotonic_ms();
        let before = self.observation.store.snapshot();
        let saturated = self.observation.observe(frame, now);
        self.consumed_revision
            .store(frame.revision, Ordering::Release);
        let after = self.observation.store.snapshot();
        let changed = before != after || !saturated.is_empty();
        let mut current = self.current.lock();
        for id in saturated {
            current.failures.insert(id, "supervision_capacity");
        }
        if before != after {
            for relation in after.iter().filter(|relation| {
                relation.status == RelationStatus::NeedsReconcile
                    && before
                        .iter()
                        .any(|old| old.id == relation.id && old.status == RelationStatus::Active)
            }) {
                if let Some(auth) = current.authorizations.get(&relation.id) {
                    let reconcile_epoch = self
                        .observation
                        .store
                        .reconcile_epoch(&relation.id)
                        .unwrap_or(0);
                    self.retire_domain(auth, reconcile_epoch);
                }
            }
        }
        let current_ref = &mut *current;
        let session = current_ref.session.as_deref();
        let owner_generation = current_ref.owner_generation;
        let authorizations = &current_ref.authorizations;
        let invalidated = retain_reports(&mut current_ref.reports, |report| {
            let Some(auth) = authorizations.get(&report.relation_id) else {
                return false;
            };
            let frame_row = frame
                .value
                .instances
                .iter()
                .find(|row| exact_row(row, &auth.target) && row.projection.is_some());
            with_report_if_current(
                self,
                session,
                owner_generation,
                authorizations,
                Some(auth.coding_revision),
                auth,
                report,
                LiveRowEvidence::Published(frame_row),
                now,
                || (),
            )
            .is_some()
        });
        let wake_deferred = if current_ref.reports.is_empty() {
            self.snapshot_report_deferred
                .store(false, Ordering::Release);
            false
        } else {
            self.snapshot_report_deferred.swap(false, Ordering::AcqRel)
        };
        (changed || !invalidated.is_empty() || wake_deferred)
            .then(|| current.update_notice(invalidated))
    }

    fn retire_domain(&self, auth: &Authorization, reconcile_epoch: u64) {
        let Ok(id) = Uuid::parse_str(&auth.relation.id) else {
            return;
        };
        let host = self.host.clone();
        let owner = auth.relation.owner.epoch;
        let task = auth.relation.task_revision;
        let fut = async move {
            host.retire_supervisor_domain_at_generation(id, owner, task, reconcile_epoch)
                .await;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(fut);
        } else {
            tauri::async_runtime::spawn(fut);
        }
    }

    fn deactivate(&self, current: &mut Current, id: &str) -> Vec<String> {
        let invalidated = retain_reports(&mut current.reports, |report| report.relation_id != id);
        current.failures.remove(id);
        if let Some(auth) = current.authorizations.remove(id) {
            auth.budget.revoke();
            let reconcile_epoch = self.observation.store.reconcile_epoch(id).unwrap_or(0);
            let _ = self.observation.stop(id, &auth.relation.owner);
            let _ = self
                .observation
                .store
                .remove_disabled(id, &auth.relation.owner);
            self.retire_domain(&auth, reconcile_epoch);
        }
        invalidated
    }

    fn set_session(&self, session: Option<String>) -> SupervisionUpdate {
        let mut current = self.current.lock();
        if current.session == session {
            return current.update_notice(Vec::new());
        }
        current.owner_generation = current.owner_generation.wrapping_add(1);
        current.session = session;
        self.snapshot_report_deferred
            .store(false, Ordering::Release);
        let ids: Vec<_> = current.authorizations.keys().cloned().collect();
        let mut invalidated = Vec::new();
        for id in ids {
            invalidated.extend(self.deactivate(&mut current, &id));
        }
        let _ = self.observation.prune_disabled_or_overflow();
        current.update_notice(invalidated)
    }

    fn frame<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Arc<LocalObservationFrame> {
        app.state::<Arc<AgentObservationState>>()
            .observation_feed()
            .snapshot()
    }

    fn live_row<R: tauri::Runtime>(
        &self,
        app: &tauri::AppHandle<R>,
        target: &SupervisorTarget,
    ) -> Option<FeedInstance> {
        let pty = app.state::<PtyState>();
        app.state::<Arc<AgentObservationState>>()
            .sample_current_instance(&pty, &self.catalog, &target.pane_id)
            .filter(|row| exact_row(row, target) && row.projection.is_some())
    }

    fn coding_revision<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Option<u64> {
        let auth = app.state::<AuthState>();
        let snapshot = auth.snapshot.try_read().ok()?;
        snapshot.as_ref()?;
        Self::coding_generation(app)
    }

    fn coding_generation<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Option<u64> {
        let llm = app.state::<LLMState>();
        let revision = llm.coordination_coding_requests.lock().ok()?;
        llm.coordination_coding_mode
            .load(Ordering::SeqCst)
            .then_some(*revision)
    }

    /// 内存态快速授权复核：不运行阻塞 OS 采样，也不受例行 2s watcher 更新窗口影响。
    fn fast_auth_valid<R: tauri::Runtime>(
        &self,
        app: &tauri::AppHandle<R>,
        current: &Current,
        auth: &Arc<Authorization>,
    ) -> bool {
        if current.session.as_ref() != Some(&auth.relation.owner.session_id)
            || current.owner_generation != auth.owner_generation
            || !current
                .authorizations
                .get(&auth.relation.id)
                .is_some_and(|cur| Arc::ptr_eq(cur, auth))
        {
            return false;
        }
        let auth_state = app.state::<AuthState>();
        let Ok(login) = auth_state.snapshot.try_read() else {
            return false;
        };
        if login.is_none() {
            return false;
        }
        let llm = app.state::<LLMState>();
        let Ok(revision) = llm.coordination_coding_requests.lock() else {
            return false;
        };
        if *revision != auth.coding_revision || !llm.coordination_coding_mode.load(Ordering::SeqCst)
        {
            return false;
        }
        let gateway = app.state::<GatewayTauriState>();
        gateway.live_endpoint().is_some()
            && gateway.consumer_bridge().snapshot_revision() == auth.route.route_revision
    }

    fn with_authorization_gate_status<R: tauri::Runtime, Out>(
        &self,
        app: &tauri::AppHandle<R>,
        current: &mut Current,
        auth: &Arc<Authorization>,
        commit: impl FnOnce(&mut Current, &FeedInstance) -> Out,
    ) -> GateOutcome<Out> {
        if current.session.as_ref() != Some(&auth.relation.owner.session_id)
            || current.owner_generation != auth.owner_generation
            || !current
                .authorizations
                .get(&auth.relation.id)
                .is_some_and(|current| Arc::ptr_eq(current, auth))
        {
            return GateOutcome::Denied;
        }
        let auth_state = app.state::<AuthState>();
        let Ok(login) = auth_state.snapshot.try_read() else {
            return GateOutcome::Denied;
        };
        if login.is_none() {
            return GateOutcome::Denied;
        }
        let llm = app.state::<LLMState>();
        let Ok(revision) = llm.coordination_coding_requests.lock() else {
            return GateOutcome::Denied;
        };
        if *revision != auth.coding_revision || !llm.coordination_coding_mode.load(Ordering::SeqCst)
        {
            return GateOutcome::Denied;
        }
        let gateway = app.state::<GatewayTauriState>();
        if gateway.live_endpoint().is_none()
            || gateway.consumer_bridge().snapshot_revision() != auth.route.route_revision
        {
            return GateOutcome::Denied;
        }
        let pty = app.state::<PtyState>();
        let observation = app.state::<Arc<AgentObservationState>>();
        let result = observation
            .with_current_instance(
                &pty,
                &self.catalog,
                &auth.target.pane_id,
                true,
                |row, frame| {
                    if self.consumed_revision.load(Ordering::Acquire) != frame.revision {
                        return GateOutcome::Contended;
                    }
                    if auth.matches_process(&row)
                        && facts_match_consumed_frame(&row, frame, &auth.target, frame.revision)
                    {
                        GateOutcome::Committed(commit(current, &row))
                    } else {
                        GateOutcome::Denied
                    }
                },
            )
            .unwrap_or(GateOutcome::Contended);
        drop(revision);
        drop(login);
        result
    }

    /// 锁序为本机 owner → 登录 → Coding → 采样源 → store/预算；回调不跨 await。
    fn with_authorization_gate<R: tauri::Runtime, Out>(
        &self,
        app: &tauri::AppHandle<R>,
        current: &mut Current,
        auth: &Arc<Authorization>,
        commit: impl FnOnce(&mut Current, &FeedInstance) -> Out,
    ) -> Option<Out> {
        match self.with_authorization_gate_status(app, current, auth, commit) {
            GateOutcome::Committed(out) => Some(out),
            GateOutcome::Contended | GateOutcome::Denied => None,
        }
    }

    fn current_auth<R: tauri::Runtime>(
        &self,
        app: &tauri::AppHandle<R>,
        auth: &Arc<Authorization>,
    ) -> bool {
        let current = self.current.lock();
        current.session.as_ref() == Some(&auth.relation.owner.session_id)
            && current.owner_generation == auth.owner_generation
            && current
                .authorizations
                .get(&auth.relation.id)
                .is_some_and(|current| Arc::ptr_eq(current, auth))
            && Self::coding_revision(app) == Some(auth.coding_revision)
            && app.state::<GatewayTauriState>().live_endpoint().is_some()
            && app
                .state::<GatewayTauriState>()
                .consumer_bridge()
                .snapshot_revision()
                == auth.route.route_revision
    }

    fn validate_job<R: tauri::Runtime>(
        &self,
        app: &tauri::AppHandle<R>,
        auth: &Arc<Authorization>,
        job: &SupervisorJob,
    ) -> bool {
        self.current_auth(app, auth)
            && !*job.cancel.borrow()
            && self
                .observation
                .store
                .validate_job(job, monotonic_ms())
                .is_ok()
            && self.observation.target_is_current(&Self::frame(app), job)
            && self
                .live_row(app, &auth.target)
                .is_some_and(|row| auth.matches_process(&row))
            && self.current_auth(app, auth)
    }

    pub(crate) fn start(app: tauri::AppHandle, state: Arc<Self>) {
        let feed = app.state::<Arc<AgentObservationState>>().observation_feed();
        let (initial, mut frames) = feed.subscribe();
        let mut stopping = feed.subscribe_shutdown();
        tauri::async_runtime::spawn(async move {
            let _ = state.observe(&initial);
            let mut tick = tokio::time::interval(Duration::from_millis(250));
            loop {
                tokio::select! {
                    biased;
                    _ = stopping.changed() => break,
                    event = frames.recv() => {
                        let notice = match event {
                            ObservationEvent::Frame(frame) => state.observe(&frame),
                            ObservationEvent::Gap => frames.recover().and_then(|frame| state.observe(&LocalObservationFrame {
                                epoch: frame.epoch.clone(), revision: frame.revision,
                                value: frame.value.clone(), edges: Vec::new(), gap: true,
                            })),
                        };
                        if let Some(notice) = notice { let _ = app.emit(UPDATED, notice); }
                    }
                    _ = tick.tick() => state.tick(&app),
                }
            }
            state.shutdown();
        });
    }

    fn shutdown(&self) {
        let mut current = self.current.lock();
        current.owner_generation = current.owner_generation.wrapping_add(1);
        current.session = None;
        current.reports.clear();
        current.failures.clear();
        self.snapshot_report_deferred
            .store(false, Ordering::Release);
        for (id, auth) in current.authorizations.drain() {
            auth.budget.revoke();
            let reconcile_epoch = self.observation.store.reconcile_epoch(&id).unwrap_or(0);
            let _ = self.observation.stop(&id, &auth.relation.owner);
            let _ = self
                .observation
                .store
                .remove_disabled(&id, &auth.relation.owner);
            self.retire_domain(&auth, reconcile_epoch);
        }
        let _ = self.observation.prune_disabled_or_overflow();
    }

    fn tick(self: &Arc<Self>, app: &tauri::AppHandle) {
        self.tick_with_dispatcher_at(app, monotonic_ms(), |state, app, auth, job| {
            tauri::async_runtime::spawn(async move {
                state.run_job(app, auth, job).await;
            });
        });
    }

    fn tick_with_dispatcher_at<R: tauri::Runtime>(
        self: &Arc<Self>,
        app: &tauri::AppHandle<R>,
        now: u64,
        mut dispatch: impl FnMut(Arc<Self>, tauri::AppHandle<R>, Arc<Authorization>, SupervisorJob),
    ) {
        let mode = Self::coding_generation(app);
        let notice = {
            let mut current = self.current.lock();
            let owner_generation = current.owner_generation;
            let ids: Vec<_> = current
                .authorizations
                .iter()
                .filter(|(_, auth)| {
                    Some(auth.coding_revision) != mode || owner_generation != auth.owner_generation
                })
                .map(|(id, _)| id.clone())
                .collect();
            let changed = !ids.is_empty();
            let mut invalidated = Vec::new();
            for id in ids {
                invalidated.extend(self.deactivate(&mut current, &id));
            }
            invalidated.extend(retain_reports(&mut current.reports, |report| {
                report.expires_ms > now
            }));
            (changed || !invalidated.is_empty()).then(|| current.update_notice(invalidated))
        };
        if let Some(notice) = notice {
            let _ = app.emit(UPDATED, notice);
        }
        self.observation.store.expire(now);
        while let Some(job) = self.observation.store.next(now) {
            let auth = {
                let current = self.current.lock();
                current
                    .authorizations
                    .get(&job.relation_id)
                    .filter(|auth| {
                        current.session.as_ref() == Some(&auth.relation.owner.session_id)
                            && current.owner_generation == auth.owner_generation
                    })
                    .cloned()
            };
            if let Some(auth) = auth {
                dispatch(self.clone(), app.clone(), auth, job);
            } else {
                self.observation.store.discard(job);
            }
        }
    }

    fn record_job_failure<R: tauri::Runtime>(
        &self,
        app: &tauri::AppHandle<R>,
        auth: &Arc<Authorization>,
        code: &'static str,
    ) {
        if Self::coding_revision(app) == Some(auth.coding_revision) {
            let mut current = self.current.lock();
            if current.session.as_ref() == Some(&auth.relation.owner.session_id)
                && current.owner_generation == auth.owner_generation
                && current
                    .authorizations
                    .get(&auth.relation.id)
                    .is_some_and(|cur| Arc::ptr_eq(cur, auth))
            {
                current.failures.insert(auth.relation.id.clone(), code);
            }
        }
    }

    fn publish_report_claim<R: tauri::Runtime, Out>(
        &self,
        app: &tauri::AppHandle<R>,
        claim: impl FnOnce(&mut Current, Option<usize>) -> (Out, Option<SupervisionUpdate>),
    ) -> Option<Out> {
        let (outcome, notice) = {
            let mut current = self.current.lock();
            let evict = if current.reports.len() >= REPORT_LIMIT {
                Some(
                    current
                        .reports
                        .iter()
                        .position(|report| !report.is_reserved())?,
                )
            } else {
                None
            };
            claim(&mut current, evict)
        };
        // 逐出水位已在 Current 中提交，解锁后先通知，再进入项目记忆等后置工作。
        if let Some(notice) = notice {
            let _ = app.emit(UPDATED, notice);
        }
        Some(outcome)
    }

    async fn run_job(
        self: Arc<Self>,
        app: tauri::AppHandle,
        auth: Arc<Authorization>,
        job: SupervisorJob,
    ) {
        let job = Arc::new(job);
        let result = self.run_model(&app, &auth, &job).await;
        let job = job.as_ref().clone();
        self.finish_job_outcome(&app, &auth, job, result, &AppJobGate(self.as_ref(), &app))
            .await;
    }

    async fn finish_job_outcome<R: tauri::Runtime, G: JobGate>(
        self: &Arc<Self>,
        app: &tauri::AppHandle<R>,
        auth: &Arc<Authorization>,
        job: SupervisorJob,
        result: Result<SupervisorModelReport, &'static str>,
        gate: &G,
    ) {
        match result {
            Ok(SupervisorModelReport {
                mut details,
                facts: model_facts,
            }) => {
                let mut job_valid = false;
                for attempt in 0..5usize {
                    if gate.validate_job(auth, &job) {
                        job_valid = true;
                        break;
                    }
                    let retryable = attempt + 1 < 5
                        && {
                            let current = self.current.lock();
                            self.fast_auth_valid(app, &current, auth)
                        }
                        && !*job.cancel.borrow()
                        && self
                            .observation
                            .store
                            .validate_job(&job, monotonic_ms())
                            .is_ok();
                    if !retryable {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(15 * (attempt as u64 + 1))).await;
                }
                if !job_valid {
                    let _ = kaya_core::app_log::io::append_line(
                        "supervision",
                        "warn",
                        serde_json::json!({
                            "stage": "validate_job_failed",
                            "relation_id": auth.relation.id,
                            "task_rev": job.task_revision,
                            "obs_rev": job.observation_revision,
                        }),
                    )
                    .await;
                    if !self.observation.store.abandon(job, monotonic_ms()) {
                        self.record_job_failure(app, auth, STALE);
                        let _ = app.emit(UPDATED, ());
                    }
                    return;
                }
                let task_revision = job.task_revision.to_string();
                let observation_revision = job.observation_revision.to_string();
                let task_rev_num = job.task_revision;
                let obs_rev_num = job.observation_revision;
                let Ok(ticket) = self.observation.store.finish(job, monotonic_ms()) else {
                    let _ = kaya_core::app_log::io::append_line(
                        "supervision",
                        "warn",
                        serde_json::json!({
                            "stage": "finish_stale",
                            "relation_id": auth.relation.id,
                            "task_rev": task_rev_num,
                            "obs_rev": obs_rev_num,
                        }),
                    )
                    .await;
                    self.record_job_failure(app, auth, STALE);
                    let _ = app.emit(UPDATED, ());
                    return;
                };
                let id = &auth.relation.id;
                let mut claimed = false;
                let mut ticket = Some(ticket);
                for attempt in 0..5usize {
                    let Some(retry) = self.publish_report_claim(app, |current, evict| {
                        let gate_res = gate.with_gate(current, auth, |current, row| {
                            if observation_facts(row).as_ref() != Some(&model_facts) {
                                return None;
                            }
                            let facts = serde_json::to_string(&model_facts).ok()?;
                            details.facts = vec![facts];
                            let claimed_report = self
                                .observation
                                .store
                                .claim(ticket.take()?, monotonic_ms())
                                .ok()?;
                            let report = ReceivedReport {
                                id: Uuid::new_v4(),
                                chat_reservation: None,
                                relation_id: id.clone(),
                                reconcile_epoch: claimed_report.reconcile_epoch,
                                claim_seq: claimed_report.claim_seq,
                                publication: SupervisorReport {
                                    instance_ref: id.clone(),
                                    task_revision: task_revision.clone(),
                                    observation_revision: observation_revision.clone(),
                                    details: details.clone(),
                                    expires_at_ms: (chrono::Utc::now().timestamp_millis().max(0)
                                        as u64)
                                        + REPORT_LIFETIME_MS,
                                },
                                expires_ms: monotonic_ms() + REPORT_LIFETIME_MS,
                                used_in_chat: false,
                            };
                            claimed = true;
                            #[cfg(feature = "isolated-test")]
                            kaya_core::g2_safety_audit::record_non_pty_effect(
                                kaya_core::g2_safety_audit::NonPtyEffectKind::SupervisionReport,
                            );
                            Some(current.insert_report(report, evict))
                        });
                        let retry = gate_res.is_none()
                            && attempt + 1 < 5
                            && self.fast_auth_valid(app, current, auth);
                        (retry, gate_res.flatten())
                    }) else {
                        if let Some(t) = ticket.take() {
                            self.observation.store.discard_delivery(t);
                        }
                        self.record_job_failure(app, auth, "supervision_capacity");
                        let _ = app.emit(UPDATED, ());
                        return;
                    };
                    if !retry {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(15 * (attempt as u64 + 1))).await;
                }
                if claimed {
                    let _ = kaya_core::app_log::io::append_line(
                        "supervision",
                        "info",
                        serde_json::json!({
                            "stage": "claimed",
                            "relation_id": auth.relation.id,
                            "task_rev": task_rev_num,
                            "obs_rev": obs_rev_num,
                        }),
                    )
                    .await;
                } else {
                    let requeued = ticket.take().is_some_and(|t| {
                        self.observation.store.abandon_delivery(t, monotonic_ms())
                    });
                    let _ = kaya_core::app_log::io::append_line(
                        "supervision",
                        "warn",
                        serde_json::json!({
                            "stage": "claim_abandoned",
                            "relation_id": auth.relation.id,
                            "task_rev": task_rev_num,
                            "obs_rev": obs_rev_num,
                            "requeued": requeued,
                        }),
                    )
                    .await;
                    if !requeued {
                        self.record_job_failure(app, auth, STALE);
                        let _ = app.emit(UPDATED, ());
                    }
                }
            }
            Err(code) => {
                if code == "supervision_capacity" {
                    self.observation
                        .store
                        .defer_for_capacity(job, monotonic_ms());
                } else if code == STALE {
                    self.observation.store.abandon(job, monotonic_ms());
                } else {
                    self.observation.store.discard(job);
                }
                self.record_job_failure(app, auth, code);
                let _ = app.emit(UPDATED, ());
            }
        }
    }

    async fn run_model(
        self: &Arc<Self>,
        app: &tauri::AppHandle,
        auth: &Arc<Authorization>,
        job: &Arc<SupervisorJob>,
    ) -> Result<SupervisorModelReport, &'static str> {
        let gateway = app.state::<GatewayTauriState>();
        if gateway.live_endpoint().is_none()
            || gateway.consumer_bridge().snapshot_revision() != auth.route.route_revision
            || !auth.budget.admits_upper_bound()
        {
            return Err(NO_BUDGET_PROOF);
        }
        let mut facts = None;
        let mut run_cwd = None;
        for attempt in 0..5usize {
            let should_retry = {
                let mut current = self.current.lock();
                let mut job_invalid = false;
                let gate_res = self.with_authorization_gate(app, &mut current, auth, |_, row| {
                    let res = self
                        .observation
                        .store
                        .with_current_job(job, monotonic_ms(), || observation_facts(row))
                        .ok()
                        .flatten();
                    if res.is_none() {
                        job_invalid = true;
                        return None;
                    }
                    let sampled_cwd = sample_verified_target_cwd(app, &auth.target, row);
                    res.map(|f| (f, sampled_cwd))
                });
                let gate_missing = gate_res.is_none();
                if let Some((found_facts, found_cwd)) = gate_res.flatten() {
                    facts = Some(found_facts);
                    run_cwd = found_cwd;
                    false
                } else {
                    gate_missing
                        && !job_invalid
                        && attempt + 1 < 5
                        && self.fast_auth_valid(app, &current, auth)
                        && !*job.cancel.borrow()
                        && self
                            .observation
                            .store
                            .validate_job(job, monotonic_ms())
                            .is_ok()
                }
            };
            if facts.is_some() || !should_retry {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15 * (attempt as u64 + 1))).await;
        }
        let facts = facts.ok_or(STALE)?;
        let triggers: Vec<_> = job
            .events
            .iter()
            .map(|event| format!("{:?}", event.reason))
            .collect();
        let context = serde_json::json!({"authorized_task": auth.task, "observed": &facts, "triggers": triggers});
        let permit = Arc::new(JobPermit {
            state: self.clone(),
            app: app.clone(),
            auth: auth.clone(),
            job: job.clone(),
            facts: facts.clone(),
            last_reject_contended: AtomicBool::new(false),
        });
        let snapshot = {
            let permit = permit.clone();
            Arc::new(move || {
                let mut reply = None;
                permit.with_current(&mut || reply = serde_json::to_string(&permit.facts).ok());
                reply
            })
        };
        let expires_ms = job
            .events
            .iter()
            .map(|event| event.expires_ms)
            .min()
            .ok_or(STALE)?;
        #[cfg(feature = "isolated-test")]
        kaya_core::g2_safety_audit::record_non_pty_effect(
            kaya_core::g2_safety_audit::NonPtyEffectKind::SupervisionTurn,
        );
        let relation_uuid = Uuid::parse_str(&auth.relation.id).map_err(|_| STALE)?;
        let access = kaya_core::memory::scope::ProjectRegistryAccess::from_option_strict(
            app.try_state::<kaya_core::llm::state::LLMState>()
                .and_then(|s| s.coordination.as_ref().map(|c| c.projects().clone())),
            "coordination_unavailable",
        );
        let supervisor_scope_key = kaya_core::memory::scope::CallerScope::from_cwd_with_access(
            run_cwd.as_deref(),
            &access,
        )
        .scope_key();
        let codex_host = app.state::<CodexRuntimeState>().host();
        codex_host.bind_supervisor_memory_scope(
            relation_uuid,
            auth.relation.owner.epoch,
            job.task_revision,
            job.reconcile_epoch,
            &supervisor_scope_key,
        );
        let result = match codex_host
            .run_supervisor_turn_at_generation(
                SupervisorCodexTurn {
                    relation_id: relation_uuid,
                    owner_epoch: auth.relation.owner.epoch,
                    task_revision: job.task_revision,
                    route: SupervisorCodexRoute {
                        route: auth.route.route.clone(),
                        revision: auth.route.route_revision,
                        context_upper: auth.context_upper,
                    },
                    locale: auth.locale,
                    context: context.to_string(),
                    snapshot,
                    budget: auth.budget.clone(),
                    permit,
                    expires_ms,
                    abort_rx: job.cancel.clone(),
                },
                job.reconcile_epoch,
            )
            .await
        {
            Ok(text) => text,
            Err(error) => {
                let code = match error {
                    kaya_core::chat_runtime::RuntimeError::DomainPoolFull => "supervision_capacity",
                    kaya_core::chat_runtime::RuntimeError::RouteRevoked => NO_BUDGET_PROOF,
                    kaya_core::chat_runtime::RuntimeError::Interrupted => STALE,
                    _ => "supervision_report_failed",
                };
                let _ = kaya_core::app_log::io::append_line(
                    "supervision",
                    "warn",
                    serde_json::json!({
                        "stage": "codex_turn_err",
                        "relation_id": auth.relation.id,
                        "task_rev": job.task_revision,
                        "obs_rev": job.observation_revision,
                        "runtime_err": error.code(),
                        "code": code,
                    }),
                )
                .await;
                return Err(code);
            }
        };
        let text_bytes = result.len();
        let Some(details) = ReportDetails::parse(&result) else {
            let _ = kaya_core::app_log::io::append_line(
                "supervision",
                "warn",
                serde_json::json!({
                    "stage": "report_parse_failed",
                    "relation_id": auth.relation.id,
                    "task_rev": job.task_revision,
                    "obs_rev": job.observation_revision,
                    "text_bytes": text_bytes,
                }),
            )
            .await;
            return Err("supervision_report_failed");
        };
        Ok(SupervisorModelReport { details, facts })
    }
}

pub(crate) fn shutdown_on_exit(app: &tauri::AppHandle) {
    if let Ok(state) = SupervisionState::available(app) {
        state.shutdown();
    }
}

pub(crate) fn owns_legacy_notice<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    session: &str,
    pane: &str,
) -> bool {
    let Ok(state) = SupervisionState::available(app) else {
        return false;
    };
    let current = state.current.lock();
    let mode = SupervisionState::coding_revision(app);
    current.session.as_deref() == Some(session)
        && current.authorizations.values().any(|auth| {
            auth.target.pane_id == pane
                && auth.owner_generation == current.owner_generation
                && Some(auth.coding_revision) == mode
                && state.observation.store.target_is_current(
                    &auth.relation.id,
                    &auth.relation.owner,
                    &auth.target,
                )
                && state
                    .live_row(app, &auth.target)
                    .is_some_and(|row| auth.matches_process(&row))
        })
}

#[derive(Clone, PartialEq, Eq, Serialize)]
struct SupervisorFacts {
    #[serde(flatten)]
    projection: Facts,
    source: &'static str,
}

fn observation_facts(row: &FeedInstance) -> Option<SupervisorFacts> {
    Some(SupervisorFacts {
        projection: Facts::from(row.projection.as_ref()?),
        source: if row.anchor.as_ref()?.native.is_some() {
            "native_and_screen"
        } else {
            "screen_only"
        },
    })
}

fn ensure_main(window: &tauri::WebviewWindow) -> Result<(), String> {
    if window.label() == "main" {
        Ok(())
    } else {
        Err(UNAVAILABLE.into())
    }
}

trait JobGate: Sync {
    fn validate_job(&self, auth: &Arc<Authorization>, job: &SupervisorJob) -> bool;
    fn with_gate<Out>(
        &self,
        current: &mut Current,
        auth: &Arc<Authorization>,
        commit: impl FnOnce(&mut Current, &FeedInstance) -> Out,
    ) -> Option<Out>;
}

struct AppJobGate<'a, R: tauri::Runtime>(&'a SupervisionState, &'a tauri::AppHandle<R>);

impl<R: tauri::Runtime> JobGate for AppJobGate<'_, R> {
    fn validate_job(&self, auth: &Arc<Authorization>, job: &SupervisorJob) -> bool {
        self.0.validate_job(self.1, auth, job)
    }

    fn with_gate<Out>(
        &self,
        current: &mut Current,
        auth: &Arc<Authorization>,
        commit: impl FnOnce(&mut Current, &FeedInstance) -> Out,
    ) -> Option<Out> {
        self.0
            .with_authorization_gate(self.1, current, auth, commit)
    }
}

impl SupervisionState {
    fn stop_relation(&self, id: &str) -> SupervisionUpdate {
        let mut current = self.current.lock();
        let mut invalidated = Vec::new();
        if current.authorizations.contains_key(id) {
            invalidated = self.deactivate(&mut current, id);
        } else if let Some(relation) =
            self.observation
                .store
                .snapshot()
                .into_iter()
                .find(|relation| {
                    relation.id == id
                        && current.session.as_ref() == Some(&relation.owner.session_id)
                })
        {
            current.failures.remove(id);
            let _ = self.observation.stop(id, &relation.owner);
            let _ = self.observation.store.remove_disabled(id, &relation.owner);
        }
        current.update_notice(invalidated)
    }

    fn request_update(
        &self,
        id: &str,
        now: u64,
    ) -> (Option<SupervisionUpdate>, Result<(), String>) {
        let mut current = self.current.lock();
        let Some(session) = current.session.as_deref() else {
            return (None, Err(STALE.into()));
        };
        let req_res = self.observation.request(id, session, now);
        let disqualified = matches!(
            req_res,
            Ok(()) | Err(kaya_core::supervision::SupervisionError::QueueFull)
        );
        if !disqualified {
            return (None, Err(STALE.into()));
        }
        let invalidated = retain_reports(&mut current.reports, |report| report.relation_id != id);
        let notice = current.update_notice(invalidated);
        drop(current);
        (Some(notice), req_res.map_err(|_| STALE.into()))
    }
}

#[tauri::command]
pub(crate) async fn supervision_session_set(
    window: tauri::WebviewWindow,
    session_id: Option<String>,
) -> Result<(), String> {
    ensure_main(&window)?;
    let state = SupervisionState::available(window.app_handle())?;
    let session = session_id.filter(|id| {
        !id.is_empty()
            && id.len() < 96
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    });
    let notice = tauri::async_runtime::spawn_blocking(move || state.set_session(session))
        .await
        .map_err(|_| UNAVAILABLE.to_string())?;
    let _ = window.emit(UPDATED, notice);
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FollowArgs {
    session_id: String,
    pane_id: String,
    agent_id: String,
    pty_session_id: String,
    generation: String,
    provider_id: String,
    model_id: String,
    task: String,
    max_tokens: u64,
    max_nanousd: u64,
    input_nanousd_per_token: u64,
    output_nanousd_per_token: u64,
    locale: Locale,
}

fn resolve_budget<R: tauri::Runtime>(
    args: &FollowArgs,
    app: &tauri::AppHandle<R>,
    state: &SupervisionState,
    route: &ResolvedCodexRoute,
) -> Result<(u64, Arc<SupervisorBudget>), String> {
    let denied = || NO_BUDGET_PROOF.to_owned();
    let library =
        crate::model_library::load_library(&state.home.join(".kaya").join("model-library.json"))
            .map_err(|_| denied())?;
    let preset_id = crate::model_library::providers_of(&library)
        .map_err(|_| denied())?
        .into_iter()
        .find(|provider| provider.id == route.provider_id)
        .and_then(|provider| provider.preset_id)
        .ok_or_else(denied)?;
    let gateway = app.state::<GatewayTauriState>();
    let proof = SupervisorContextProof::from_catalog(
        &ConsumerGrantRequest {
            kind: ConsumerKind::CodexSupervisor,
            endpoint: gateway.live_endpoint().ok_or_else(denied)?,
            process: kaya_core::process::identity::ProcessIdentity {
                pid: 0,
                started_at: 0,
            },
            route: route.route.clone(),
            expected_revision: route.route_revision,
            ttl_secs: 1,
        },
        &preset_id,
    )
    .map_err(|_| denied())?;
    let context = proof.context_upper();
    let output = 1024u64.min(proof.output_upper());
    let minimum = context
        .checked_mul(args.input_nanousd_per_token)
        .and_then(|input| {
            output
                .checked_mul(args.output_nanousd_per_token)
                .and_then(|output| input.checked_add(output))
        })
        .ok_or_else(denied)?;
    if args.max_tokens < context + output || args.max_nanousd < minimum {
        return Err(denied());
    }
    let budget = SupervisorBudget::new(SupervisorBudgetLimits {
        max_tokens: args.max_tokens,
        max_nanousd: args.max_nanousd,
        max_input_per_attempt: context,
        max_output_per_attempt: output,
        input_nanousd_per_token: args.input_nanousd_per_token,
        output_nanousd_per_token: args.output_nanousd_per_token,
    })
    .map_err(|_| denied())?;
    Ok((context, budget))
}

async fn run_supervision_follow<R, RouteFn, RouteFut, BudgetFn, FrameFn, LiveRowFn>(
    app: &tauri::AppHandle<R>,
    state: &Arc<SupervisionState>,
    args: FollowArgs,
    resolve_route: RouteFn,
    resolve_budget_fn: BudgetFn,
    snapshot_frame: FrameFn,
    verify_live_row: LiveRowFn,
) -> Result<(), String>
where
    R: tauri::Runtime,
    RouteFn: FnOnce(String, String) -> RouteFut,
    RouteFut: std::future::Future<Output = Result<ResolvedCodexRoute, String>>,
    BudgetFn: FnOnce(
            &FollowArgs,
            &SupervisionState,
            &ResolvedCodexRoute,
        ) -> Result<(u64, Arc<SupervisorBudget>), String>
        + Send
        + 'static,
    FrameFn: FnOnce() -> Arc<LocalObservationFrame> + Send + 'static,
    LiveRowFn: FnOnce(&SupervisorTarget) -> Option<InstanceIdentity> + Send + 'static,
{
    let owner_generation = {
        let current = state.current.lock();
        if current.session.as_ref() != Some(&args.session_id) {
            return Err(STALE.into());
        }
        current.owner_generation
    };
    let auth = app.state::<AuthState>();
    crate::auth_tauri::require_login(&auth).await?;
    let coding_revision = SupervisionState::coding_revision(app).ok_or(STALE)?;
    if args.task.len() > TASK_BYTES {
        return Err("supervision_task_too_long".into());
    }
    let task = scrub_text(&args.task, ScrubLevel::Strict).text;
    if task.len() > TASK_BYTES {
        return Err("supervision_task_too_long".into());
    }
    let route = resolve_route(args.provider_id.clone(), args.model_id.clone()).await?;
    let app_blocking = app.clone();
    let state_blocking = state.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let (context_upper, budget) = resolve_budget_fn(&args, &state_blocking, &route)?;
        let frame = snapshot_frame();
        let target = frame
            .value
            .instances
            .iter()
            .filter_map(|row| row.anchor.as_ref())
            .filter_map(anchor_target)
            .find(|target| {
                target.pane_id == args.pane_id
                    && target.agent_id == args.agent_id
                    && target.pty_session_id == args.pty_session_id
                    && target.cli_generation == args.generation
            })
            .ok_or(STALE)?;
        let cli_process = verify_live_row(&target).ok_or(STALE)?;
        let mut current = state_blocking.current.lock();
        if current.session.as_ref() != Some(&args.session_id)
            || current.owner_generation != owner_generation
            || SupervisionState::coding_revision(&app_blocking) != Some(coding_revision)
        {
            return Err(STALE.into());
        }
        let relation = state_blocking
            .observation
            .bind(
                &frame,
                FollowSelection {
                    pane_id: &args.pane_id,
                    agent_id: &args.agent_id,
                    pty_session_id: &args.pty_session_id,
                    cli_generation: &args.generation,
                    cli_process,
                },
                &args.session_id,
                &Uuid::new_v4().simple().to_string(),
                &Uuid::new_v4().simple().to_string(),
                1,
            )
            .map_err(|_| "supervision_follow_failed".to_owned())?;
        current.authorizations.insert(
            relation.id.clone(),
            Arc::new(Authorization {
                relation,
                target,
                cli_process,
                owner_generation,
                coding_revision,
                route,
                context_upper,
                budget,
                locale: args.locale,
                task,
            }),
        );
        Ok(())
    })
    .await
    .map_err(|_| UNAVAILABLE.to_string())?
}

async fn resolve_supervision_route<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    provider_id: &str,
    model_id: &str,
) -> Result<ResolvedCodexRoute, String> {
    let gateway = app.state::<GatewayTauriState>();
    app.state::<CodexRuntimeState>()
        .resolve_turn_route_with_settle(&gateway, provider_id, model_id, async {
            let _ =
                crate::gateway_tauri::recover_app_gateway_for_consumer(app, "supervision_follow")
                    .await;
        })
        .await
}

#[tauri::command]
pub(crate) async fn supervision_follow(
    window: tauri::WebviewWindow,
    args: FollowArgs,
) -> Result<(), String> {
    ensure_main(&window)?;
    let app = window.app_handle();
    let state = SupervisionState::available(app)?;
    let app_for_route = app.clone();
    let app_for_budget = app.clone();
    let app_for_frame = app.clone();
    let app_for_live = app.clone();
    let state_for_live = state.clone();
    run_supervision_follow(
        app,
        &state,
        args,
        move |provider_id, model_id| async move {
            resolve_supervision_route(&app_for_route, &provider_id, &model_id).await
        },
        move |args: &FollowArgs, state: &SupervisionState, route: &ResolvedCodexRoute| {
            resolve_budget(args, &app_for_budget, state, route)
        },
        move || SupervisionState::frame(&app_for_frame),
        move |target: &SupervisorTarget| {
            state_for_live
                .live_row(&app_for_live, target)?
                .cli_process()
                .verified()
        },
    )
    .await?;
    let _ = window.emit(UPDATED, ());
    Ok(())
}

#[tauri::command]
pub(crate) async fn supervision_stop(
    window: tauri::WebviewWindow,
    id: String,
) -> Result<(), String> {
    ensure_main(&window)?;
    let state = SupervisionState::available(window.app_handle())?;
    let notice = tauri::async_runtime::spawn_blocking(move || state.stop_relation(&id))
        .await
        .map_err(|_| UNAVAILABLE.to_string())?;
    let _ = window.emit(UPDATED, notice);
    Ok(())
}

#[tauri::command]
pub(crate) async fn supervision_request(
    window: tauri::WebviewWindow,
    id: String,
) -> Result<(), String> {
    ensure_main(&window)?;
    let state = SupervisionState::available(window.app_handle())?;
    let (notice, result) =
        tauri::async_runtime::spawn_blocking(move || state.request_update(&id, monotonic_ms()))
            .await
            .map_err(|_| UNAVAILABLE.to_string())?;
    if let Some(notice) = notice {
        let _ = window.emit(UPDATED, notice);
    }
    result
}

#[derive(Serialize)]
pub(crate) struct SupervisionView {
    id: String,
    pane_id: Option<String>,
    generation: Option<String>,
    status: RelationStatus,
    issue: Option<&'static str>,
}

#[derive(Serialize)]
struct SupervisionReportView {
    #[serde(flatten)]
    report: SupervisorReport,
    display_facts: SupervisorFacts,
}

#[derive(Serialize)]
pub(crate) struct SupervisionSnapshot {
    instances: Vec<SupervisionView>,
    reports: Vec<SupervisionReportView>,
    display_revision: String,
}

fn build_supervision_snapshot<R, LiveRowFn>(
    state: &SupervisionState,
    app: &tauri::AppHandle<R>,
    now: u64,
    mut live_row: LiveRowFn,
) -> SupervisionSnapshot
where
    R: tauri::Runtime,
    LiveRowFn: FnMut(&SupervisorTarget) -> Option<FeedInstance>,
{
    // 先在短暂锁内抽取候选报告目标，释放 `state.current` 后再做 OS 进程枚举，
    // 最后短锁复验归属/代际一致并组装快照。
    let candidates: Vec<(Uuid, SupervisorTarget)> = {
        let current = state.current.lock();
        let mode = SupervisionState::coding_revision(app);
        current
            .reports
            .iter()
            .filter_map(|report| {
                if report.expires_ms <= now {
                    return None;
                }
                let auth = current.authorizations.get(&report.relation_id)?;
                if current.session.as_ref() != Some(&auth.relation.owner.session_id)
                    || auth.owner_generation != current.owner_generation
                    || mode != Some(auth.coding_revision)
                {
                    return None;
                }
                Some((report.id, auth.target.clone()))
            })
            .collect()
    };
    let sampled_rows: HashMap<Uuid, (SupervisorTarget, Option<FeedInstance>)> = candidates
        .into_iter()
        .map(|(report_id, target)| {
            let row = live_row(&target);
            (report_id, (target, row))
        })
        .collect();

    let current = state.current.lock();
    let mode = SupervisionState::coding_revision(app);
    let instances = state
        .observation
        .store
        .snapshot()
        .into_iter()
        .filter(|relation| current.session.as_ref() == Some(&relation.owner.session_id))
        .map(|relation| {
            let attached = (relation.status == RelationStatus::Active)
                .then(|| current.authorizations.get(&relation.id))
                .flatten()
                .filter(|auth| {
                    auth.owner_generation == current.owner_generation
                        && Some(auth.coding_revision) == mode
                });
            SupervisionView {
                pane_id: attached.map(|auth| auth.target.pane_id.clone()),
                generation: attached.map(|auth| auth.target.cli_generation.clone()),
                issue: current.failures.get(&relation.id).copied(),
                status: relation.status,
                id: relation.id,
            }
        })
        .collect();
    let mut deferred = false;
    let reports = current
        .reports
        .iter()
        .filter_map(|report| {
            if report.expires_ms <= now {
                return None;
            }
            let auth = current.authorizations.get(&report.relation_id)?;
            if current.session.as_ref() != Some(&auth.relation.owner.session_id)
                || auth.owner_generation != current.owner_generation
                || mode != Some(auth.coding_revision)
            {
                return None;
            }
            let Some((sampled_target, sampled_row)) = sampled_rows.get(&report.id) else {
                deferred = true;
                return None;
            };
            if sampled_target != &auth.target {
                deferred = true;
                return None;
            }
            let Some(row) = sampled_row.as_ref() else {
                deferred = true;
                return None;
            };
            if !is_report_current(
                state,
                &current,
                auth,
                report,
                LiveRowEvidence::Required(Some(row)),
                mode,
                now,
            ) {
                return None;
            }
            Some(SupervisionReportView {
                report: report.publication.clone(),
                display_facts: observation_facts(row)?,
            })
        })
        .collect();
    state
        .snapshot_report_deferred
        .store(deferred, Ordering::Release);
    SupervisionSnapshot {
        instances,
        reports,
        display_revision: current.display_revision.to_string(),
    }
}

async fn snapshot_retry_loop<F, Fut>(
    state: &SupervisionState,
    mut step: F,
) -> Result<SupervisionSnapshot, String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<SupervisionSnapshot, String>>,
{
    for attempt in 0..5usize {
        let snapshot = step().await?;
        if !state.snapshot_report_deferred.load(Ordering::Acquire) || attempt + 1 == 5 {
            return Ok(snapshot);
        }
        tokio::time::sleep(Duration::from_millis(15 * (attempt as u64 + 1))).await;
    }
    unreachable!()
}

#[cfg(test)]
async fn snapshot_with_retry<R, LiveRowFn>(
    state: &SupervisionState,
    app: &tauri::AppHandle<R>,
    mut live_row: LiveRowFn,
) -> SupervisionSnapshot
where
    R: tauri::Runtime,
    LiveRowFn: FnMut(&SupervisorTarget) -> Option<FeedInstance>,
{
    snapshot_retry_loop(state, || {
        std::future::ready(Ok::<_, String>(build_supervision_snapshot(
            state,
            app,
            monotonic_ms(),
            &mut live_row,
        )))
    })
    .await
    .expect("infallible test snapshot")
}

#[tauri::command]
pub(crate) async fn supervision_snapshot(
    window: tauri::WebviewWindow,
) -> Result<SupervisionSnapshot, String> {
    ensure_main(&window)?;
    let app = window.app_handle().clone();
    let state = SupervisionState::available(&app)?;
    snapshot_retry_loop(&state, || {
        let state = state.clone();
        let app = app.clone();
        async move {
            tauri::async_runtime::spawn_blocking(move || {
                build_supervision_snapshot(&state, &app, monotonic_ms(), |target| {
                    let pty = app.state::<PtyState>();
                    let observation = app.state::<Arc<AgentObservationState>>();
                    observation
                        .with_current_instance(
                            &pty,
                            &state.catalog,
                            &target.pane_id,
                            true,
                            |row, frame| {
                                facts_match_consumed_frame(
                                    &row,
                                    frame,
                                    target,
                                    state.consumed_revision.load(Ordering::Acquire),
                                )
                                .then_some(row)
                            },
                        )
                        .flatten()
                })
            })
            .await
            .map_err(|_| UNAVAILABLE.to_string())
        }
    })
    .await
}

fn report_matches_live_facts(report: &ReceivedReport, row: &FeedInstance) -> bool {
    let Some(current_facts) =
        observation_facts(row).and_then(|facts| serde_json::to_string(&facts).ok())
    else {
        return false;
    };
    report.publication.details.facts.first() == Some(&current_facts)
}

enum LiveRowEvidence<'a> {
    /// 实时采样须匹配实际 CLI 进程和事实。
    Required(Option<&'a FeedInstance>),
    /// 消费帧维护和在途请求续 poll 复验已发布的事实与 CLI 采样覆盖。
    Published(Option<&'a FeedInstance>),
    /// 仅在非阻塞内存快路径且测试未挂载观察源时跳过行比对。
    SkipInflightCheck,
}

#[allow(clippy::too_many_arguments)]
fn validate_report_preconditions(
    session: Option<&str>,
    owner_generation: u64,
    authorizations: &HashMap<String, Arc<Authorization>>,
    coding_revision: Option<u64>,
    auth: &Arc<Authorization>,
    report: &ReceivedReport,
    live_row: LiveRowEvidence<'_>,
    now: u64,
) -> Option<(u64, u64, u64)> {
    if report.relation_id != auth.relation.id
        || report.expires_ms <= now
        || session != Some(auth.relation.owner.session_id.as_str())
        || auth.owner_generation != owner_generation
        || coding_revision != Some(auth.coding_revision)
        || !authorizations
            .get(&report.relation_id)
            .is_some_and(|cur| Arc::ptr_eq(cur, auth))
    {
        return None;
    }
    match live_row {
        LiveRowEvidence::Required(Some(row)) => {
            if !auth.matches_process(row) || !report_matches_live_facts(report, row) {
                return None;
            }
        }
        LiveRowEvidence::Published(Some(row)) => {
            if !row.cli_process().matches_published(auth.cli_process)
                || !report_matches_live_facts(report, row)
            {
                return None;
            }
        }
        LiveRowEvidence::Required(None) | LiveRowEvidence::Published(None) => return None,
        LiveRowEvidence::SkipInflightCheck => {}
    }
    let revision = report.revision()?;
    Some((revision, report.reconcile_epoch, report.claim_seq))
}

#[allow(clippy::too_many_arguments)]
fn with_report_if_current<Out>(
    state: &SupervisionState,
    session: Option<&str>,
    owner_generation: u64,
    authorizations: &HashMap<String, Arc<Authorization>>,
    coding_revision: Option<u64>,
    auth: &Arc<Authorization>,
    report: &ReceivedReport,
    live_row: LiveRowEvidence<'_>,
    now: u64,
    commit: impl FnOnce() -> Out,
) -> Option<Out> {
    let (revision, reconcile_epoch, claim_seq) = validate_report_preconditions(
        session,
        owner_generation,
        authorizations,
        coding_revision,
        auth,
        report,
        live_row,
        now,
    )?;
    state.observation.store.with_current_report(
        &auth.relation,
        &auth.target,
        revision,
        reconcile_epoch,
        claim_seq,
        commit,
    )
}

fn is_report_current(
    state: &SupervisionState,
    current: &Current,
    auth: &Arc<Authorization>,
    report: &ReceivedReport,
    live_row: LiveRowEvidence<'_>,
    coding_revision: Option<u64>,
    now: u64,
) -> bool {
    with_report_if_current(
        state,
        current.session.as_deref(),
        current.owner_generation,
        &current.authorizations,
        coding_revision,
        auth,
        report,
        live_row,
        now,
        || (),
    )
    .is_some()
}

fn try_reserve_report_candidate(
    state: &SupervisionState,
    current: &mut Current,
    auth: &Arc<Authorization>,
    coding_revision: Option<u64>,
    report_id: Uuid,
    reservation: &Arc<Uuid>,
    row: &FeedInstance,
) -> Option<Uuid> {
    let now = monotonic_ms();
    let pos = current.reports.iter().position(|report| {
        report.id == report_id
            && !report.used_in_chat
            && report.expires_ms > now
            && !report.is_reserved()
    })?;
    let (revision, reconcile_epoch, claim_seq) = validate_report_preconditions(
        current.session.as_deref(),
        current.owner_generation,
        &current.authorizations,
        coding_revision,
        auth,
        &current.reports[pos],
        LiveRowEvidence::Required(Some(row)),
        now,
    )?;
    state.observation.store.with_current_report(
        &auth.relation,
        &auth.target,
        revision,
        reconcile_epoch,
        claim_seq,
        || {
            current.reports[pos].chat_reservation = Some(Arc::downgrade(reservation));
            report_id
        },
    )
}

/// 只有本轮临时线程的生产 grant 持有租约，撤权即使报告正文失去出站许可。
struct ChatContextLease<R: tauri::Runtime> {
    state: Arc<SupervisionState>,
    app: tauri::AppHandle<R>,
    report_id: Uuid,
    reservation: Arc<Uuid>,
}

impl<R: tauri::Runtime> ChatContextLease<R> {
    fn owns(&self, report: &ReceivedReport) -> bool {
        report.id == self.report_id
            && report
                .chat_reservation
                .as_ref()
                .and_then(Weak::upgrade)
                .is_some_and(|reservation| Arc::ptr_eq(&reservation, &self.reservation))
    }

    fn with_report<Out>(&self, commit: impl FnOnce(&ReceivedReport) -> Out) -> Option<Out> {
        let mut current = self.state.current.lock();
        let report = current.reports.iter().find(|report| self.owns(report))?;
        let auth = current.authorizations.get(&report.relation_id)?.clone();
        self.state
            .with_authorization_gate(&self.app, &mut current, &auth, |current, row| {
                let report = current.reports.iter().find(|report| self.owns(report))?;
                with_report_if_current(
                    &self.state,
                    current.session.as_deref(),
                    current.owner_generation,
                    &current.authorizations,
                    Some(auth.coding_revision),
                    &auth,
                    report,
                    LiveRowEvidence::Required(Some(row)),
                    monotonic_ms(),
                    || commit(report),
                )
            })
            .flatten()
    }

    fn latest_text(&self) -> Option<String> {
        self.with_report(|report| serde_json::to_string(&report.publication).ok())
            .flatten()
            .filter(|text| text.len() <= REPORT_CONTEXT_LIMIT)
    }

    fn acknowledge(&self) {
        let mut current = self.state.current.lock();
        if let Some(report) = current.reports.iter_mut().find(|report| self.owns(report)) {
            report.used_in_chat = true;
        }
    }
}

impl<R: tauri::Runtime> SupervisorPermit for ChatContextLease<R> {
    fn is_current(&self) -> bool {
        self.with_report(|_| ()).is_some()
    }

    fn with_current(&self, send: &mut dyn FnMut()) -> bool {
        self.with_report(|_| send()).is_some()
    }

    fn is_inflight_authorized(&self) -> bool {
        let current = self.state.current.lock();
        let Some(report) = current.reports.iter().find(|report| self.owns(report)) else {
            return false;
        };
        let Some(auth) = current.authorizations.get(&report.relation_id) else {
            return false;
        };
        if !self.state.fast_auth_valid(&self.app, &current, auth) {
            return false;
        }
        let cached_frame = self
            .app
            .try_state::<Arc<AgentObservationState>>()
            .map(|obs| obs.observation_feed().snapshot())
            .filter(|frame| frame.value.initialized);
        let live_row = match cached_frame.as_deref() {
            Some(frame) => LiveRowEvidence::Published(
                frame
                    .value
                    .instances
                    .iter()
                    .find(|row| exact_row(row, &auth.target) && row.projection.is_some()),
            ),
            None => LiveRowEvidence::SkipInflightCheck,
        };
        is_report_current(
            &self.state,
            &current,
            auth,
            report,
            live_row,
            Some(auth.coding_revision),
            monotonic_ms(),
        )
    }
}

fn reserve_live_chat_report<R: tauri::Runtime>(
    state: &SupervisionState,
    app: &tauri::AppHandle<R>,
    session: &str,
    reservation: &Arc<Uuid>,
) -> Option<Uuid> {
    let mode = SupervisionState::coding_revision(app)?;
    let mut current = state.current.lock();
    if current.session.as_deref() != Some(session) {
        return None;
    }
    let now = monotonic_ms();
    let candidates: Vec<(Uuid, Arc<Authorization>)> = current
        .reports
        .iter()
        .filter(|report| !report.used_in_chat && report.expires_ms > now && !report.is_reserved())
        .filter_map(|report| {
            let auth = current.authorizations.get(&report.relation_id)?;
            (auth.owner_generation == current.owner_generation && auth.coding_revision == mode)
                .then(|| (report.id, auth.clone()))
        })
        .collect();
    for (report_id, auth) in candidates {
        let reserved = state
            .with_authorization_gate(app, &mut current, &auth, |current, row| {
                try_reserve_report_candidate(
                    state,
                    current,
                    &auth,
                    Some(mode),
                    report_id,
                    reservation,
                    row,
                )
            })
            .flatten();
        if reserved.is_some() {
            return reserved;
        }
    }
    None
}

fn lease_chat_context_for_runtime<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    session: &str,
) -> Option<ScopedSupervisorContext> {
    let state = SupervisionState::available(&app).ok()?;
    let reservation = Arc::new(Uuid::new_v4());
    let report_id = reserve_live_chat_report(&state, &app, session, &reservation)?;
    let lease = Arc::new(ChatContextLease {
        state,
        app,
        report_id,
        reservation,
    });
    let text = lease.clone();
    let submit = lease.clone();
    Some(ScopedSupervisorContext {
        latest_text: Box::new(move || text.latest_text()),
        submitted: Box::new(move || submit.acknowledge()),
        permit: lease,
    })
}

/// 当前真实桌面 Codex 回合每次最多领取一条报告。预检失败后弱引用自然失效。
pub(crate) fn lease_chat_context<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    session: &str,
) -> Option<ScopedSupervisorContext> {
    lease_chat_context_for_runtime(app, session)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_observation_commands::feed::{
        CliProcessEvidence, ObservationEdge, ObservationFeedValue, StrongObservationAnchor,
    };
    use crate::codex_runtime_tauri::CodexRuntimeState;
    use crate::gateway_tauri::GatewayTauriState;
    use crate::pty_tauri::PtyObservationIdentity;
    use kaya_core::agents::state_projection::{project_instance, ProjectionInput};
    use kaya_core::agents::state_registry::{
        entry_snapshot, new_agent_state_registry, seed, AgentRunState,
    };
    use kaya_core::gateway::pipeline::Protocol;
    use kaya_core::gateway::state::EntryRoute;
    use kaya_core::supervision::RELATION_LIMIT;
    use tauri::Listener;

    const TEST_CLI_PROCESS: InstanceIdentity = InstanceIdentity {
        pid: 7,
        started_at: 10,
    };

    fn test_row(writer: &str, pending_input: u32) -> FeedInstance {
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane",
            "codex",
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        let mut projection = project_instance(ProjectionInput {
            pane_id: "pane".into(),
            instance: entry_snapshot(&registry, "pane").unwrap(),
            native: None,
            writer_epoch: Some(writer.into()),
            now_ms: 0,
            compatibility: None,
        });
        projection.pending.input.count = pending_input;
        FeedInstance {
            pane_id: "pane".into(),
            agent_id: "codex".into(),
            generation: Some("7:10".into()),
            session_id: Some("pty".into()),
            projection: Some(projection),
            automation_scope: None,
            #[cfg(feature = "isolated-test")]
            screen_captured_at: None,
            #[cfg(feature = "isolated-test")]
            screen_input_state: None,
            #[cfg(feature = "isolated-test")]
            screen_capture_stamp: None,
            anchor: Some(StrongObservationAnchor {
                cli_process: CliProcessEvidence::Verified(TEST_CLI_PROCESS),
                device_id: Some("device".into()),
                pane_id: "pane".into(),
                agent_id: "codex".into(),
                generation: "7:10".into(),
                pty: PtyObservationIdentity {
                    session_id: "pty".into(),
                    writer_registration: writer.into(),
                },
                native: None,
            }),
        }
    }

    fn test_frame(revision: u64, writer: &str, pending_input: u32) -> LocalObservationFrame {
        LocalObservationFrame {
            epoch: "boot".into(),
            revision,
            edges: Vec::<ObservationEdge>::new(),
            gap: false,
            value: ObservationFeedValue {
                initialized: true,
                instances: vec![test_row(writer, pending_input)],
            },
        }
    }

    fn test_auth(relation: SupervisorRelation, target: SupervisorTarget) -> Arc<Authorization> {
        test_auth_with_generation(relation, target, 1, 1)
    }

    fn test_auth_with_generation(
        relation: SupervisorRelation,
        target: SupervisorTarget,
        owner_generation: u64,
        route_revision: u64,
    ) -> Arc<Authorization> {
        let budget = SupervisorBudget::new(SupervisorBudgetLimits {
            max_tokens: 4096,
            max_nanousd: 1_000_000,
            max_input_per_attempt: 1024,
            max_output_per_attempt: 1024,
            input_nanousd_per_token: 1,
            output_nanousd_per_token: 1,
        })
        .unwrap();
        Arc::new(Authorization {
            relation,
            target,
            cli_process: TEST_CLI_PROCESS,
            owner_generation,
            coding_revision: 1,
            route: ResolvedCodexRoute {
                provider_id: "openai".into(),
                model_id: "gpt-5".into(),
                wire_model: "kaya/openai:gpt-5".into(),
                protocol: Protocol::OpenAiResponses,
                route: EntryRoute::default(),
                route_revision,
                is_limited_adapter: false,
            },
            context_upper: 1024,
            budget,
            locale: Locale::En,
            task: "watch".into(),
        })
    }

    fn test_host(home: &Path) -> Arc<CodexRuntimeHost> {
        let gw = GatewayTauriState::new(home.to_path_buf(), "com.kaya.test.supervision".into());
        CodexRuntimeState::with_verified_sidecar_for_test(home.to_path_buf(), gw.consumer_bridge())
            .host()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shutdown_and_reopen_prune_orphaned_relations_past_thirty_two_cycles() {
        let temp = tempfile::tempdir().unwrap();
        let host = test_host(temp.path());
        let mut created_ids = Vec::new();

        for cycle in 0..(RELATION_LIMIT + 6) {
            let mut frame = test_frame(1, "writer", 0);
            let gen = format!("7:{}", 10 + cycle);
            frame.value.instances[0].generation = Some(gen.clone());
            frame.value.instances[0].anchor.as_mut().unwrap().generation = gen.clone();
            let target = anchor_target(frame.value.instances[0].anchor.as_ref().unwrap()).unwrap();
            let state = SupervisionState::open(temp.path(), host.clone()).unwrap();
            let session = format!("session-{cycle}");
            state.set_session(Some(session.clone()));
            let relation = state
                .observation
                .bind(
                    &frame,
                    FollowSelection {
                        pane_id: "pane",
                        agent_id: "codex",
                        pty_session_id: "pty",
                        cli_generation: &gen,
                        cli_process: TEST_CLI_PROCESS,
                    },
                    &session,
                    "scope",
                    "consent",
                    1,
                )
                .unwrap();
            created_ids.push(relation.id.clone());
            state
                .current
                .lock()
                .authorizations
                .insert(relation.id.clone(), test_auth(relation, target));
            if cycle == 0 {
                state.shutdown();
            }
        }

        let reopened = SupervisionState::open(temp.path(), host).unwrap();
        let snapshot = reopened.observation.store.snapshot();
        assert_eq!(snapshot.len(), RELATION_LIMIT - 1);
        assert!(snapshot
            .iter()
            .all(|relation| relation.status == RelationStatus::NeedsReconcile));
        assert!(!snapshot.iter().any(|r| r.id == created_ids[0]));
        assert!(!snapshot.iter().any(|r| r.id == created_ids[1]));
        assert!(snapshot
            .iter()
            .any(|r| r.id == created_ids[RELATION_LIMIT + 5]));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn needs_reconcile_survives_open_and_session_switch_and_supports_explicit_stop() {
        let temp = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();
        app.manage(test_logged_in_auth_state().await);
        app.manage(test_llm_state(temp.path()));
        let host = test_host(temp.path());
        let frame = test_frame(1, "writer", 0);

        let relation_id = {
            let state = SupervisionState::open(temp.path(), host.clone()).unwrap();
            state.set_session(Some("session-a".into()));
            let relation = state
                .observation
                .bind(
                    &frame,
                    FollowSelection {
                        pane_id: "pane",
                        agent_id: "codex",
                        pty_session_id: "pty",
                        cli_generation: "7:10",
                        cli_process: TEST_CLI_PROCESS,
                    },
                    "session-a",
                    "scope",
                    "consent",
                    1,
                )
                .unwrap();
            relation.id
        };

        // 重启后 open() 与切换会话均不得误剪 NeedsReconcile；回到原会话仍可在快照中看到。
        let reopened = SupervisionState::open(temp.path(), host).unwrap();
        reopened.set_session(Some("session-b".into()));
        assert!(
            build_supervision_snapshot(&reopened, app.handle(), monotonic_ms(), |_| None)
                .instances
                .is_empty()
        );
        reopened.set_session(Some("session-a".into()));
        let visible = build_supervision_snapshot(&reopened, app.handle(), monotonic_ms(), |_| None);
        assert_eq!(visible.instances.len(), 1);
        assert_eq!(visible.instances[0].id, relation_id);
        assert_eq!(visible.instances[0].status, RelationStatus::NeedsReconcile);

        // 用户显式 stop 后彻底从 store 与快照移除。
        reopened.stop_relation(&relation_id);
        assert!(reopened.observation.store.snapshot().is_empty());
        assert!(
            build_supervision_snapshot(&reopened, app.handle(), monotonic_ms(), |_| None)
                .instances
                .is_empty()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bind_evicts_oldest_needs_reconcile_past_thirty_one_and_allows_multiple_active() {
        let temp = tempfile::tempdir().unwrap();
        let host = test_host(temp.path());
        let mut prior_ids = Vec::new();

        for idx in 0..(RELATION_LIMIT - 1) {
            let mut frame = test_frame(1, "writer", 0);
            let pane_id = format!("prior-pane-{idx}");
            let pty_id = format!("prior-pty-{idx}");
            let gen = format!("7:{}", 100 + idx);
            frame.value.instances[0].pane_id = pane_id.clone();
            frame.value.instances[0].generation = Some(gen.clone());
            let anchor = frame.value.instances[0].anchor.as_mut().unwrap();
            anchor.pane_id = pane_id.clone();
            anchor.pty.session_id = pty_id.clone();
            anchor.generation = gen.clone();

            let prior_state = SupervisionState::open(temp.path(), host.clone()).unwrap();
            let session = format!("prior-session-{idx}");
            prior_state.set_session(Some(session.clone()));
            let relation = prior_state
                .observation
                .bind(
                    &frame,
                    FollowSelection {
                        pane_id: &pane_id,
                        agent_id: "codex",
                        pty_session_id: &pty_id,
                        cli_generation: &gen,
                        cli_process: TEST_CLI_PROCESS,
                    },
                    &session,
                    "scope",
                    "consent",
                    1,
                )
                .unwrap();
            prior_ids.push(relation.id);
        }

        let current_state = SupervisionState::open(temp.path(), host).unwrap();
        current_state.set_session(Some("current-session".into()));
        assert_eq!(
            current_state.observation.store.snapshot().len(),
            RELATION_LIMIT - 1
        );

        let mut active_ids = Vec::new();
        for idx in 0..3 {
            let mut frame = test_frame(1, "writer", 0);
            let pane_id = format!("active-pane-{idx}");
            let pty_id = format!("active-pty-{idx}");
            let gen = format!("7:{}", 500 + idx);
            frame.value.instances[0].pane_id = pane_id.clone();
            frame.value.instances[0].generation = Some(gen.clone());
            let anchor = frame.value.instances[0].anchor.as_mut().unwrap();
            anchor.pane_id = pane_id.clone();
            anchor.pty.session_id = pty_id.clone();
            anchor.generation = gen.clone();

            let relation = current_state
                .observation
                .bind(
                    &frame,
                    FollowSelection {
                        pane_id: &pane_id,
                        agent_id: "codex",
                        pty_session_id: &pty_id,
                        cli_generation: &gen,
                        cli_process: TEST_CLI_PROCESS,
                    },
                    "current-session",
                    "scope",
                    "consent",
                    1,
                )
                .unwrap();
            assert_eq!(relation.status, RelationStatus::Active);
            active_ids.push(relation.id);
        }

        let snapshot = current_state.observation.store.snapshot();
        assert_eq!(snapshot.len(), RELATION_LIMIT);
        for active_id in &active_ids {
            assert!(snapshot
                .iter()
                .any(|r| &r.id == active_id && r.status == RelationStatus::Active));
        }
        // 最早的 2 条 NeedsReconcile（在已有 31 条上再绑第 2、第 3 条激活关系时）应被淘汰。
        assert!(!snapshot.iter().any(|r| r.id == prior_ids[0]));
        assert!(!snapshot.iter().any(|r| r.id == prior_ids[1]));
        assert!(snapshot.iter().any(|r| r.id == prior_ids[2]));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn build_supervision_snapshot_releases_current_lock_before_live_row() {
        let temp = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();
        app.manage(test_logged_in_auth_state().await);
        app.manage(test_llm_state(temp.path()));
        let state = SupervisionState::open(temp.path(), test_host(temp.path())).unwrap();
        state.set_session(Some("session".into()));

        let frame = test_frame(1, "writer", 0);
        let live_row = frame.value.instances[0].clone();
        let target = anchor_target(live_row.anchor.as_ref().unwrap()).unwrap();
        let relation = state
            .observation
            .bind(
                &frame,
                FollowSelection {
                    pane_id: "pane",
                    agent_id: "codex",
                    pty_session_id: "pty",
                    cli_generation: "7:10",
                    cli_process: TEST_CLI_PROCESS,
                },
                "session",
                "scope",
                "consent",
                1,
            )
            .unwrap();
        state.current.lock().authorizations.insert(
            relation.id.clone(),
            test_auth(relation.clone(), target.clone()),
        );
        state.observe(&frame);
        let now = monotonic_ms();
        state
            .observation
            .request(&relation.id, "session", now)
            .unwrap();
        let job = state.observation.store.next(now + 2_000).unwrap();
        let ticket = state.observation.store.finish(job, now + 2_001).unwrap();
        let claimed = state.observation.store.claim(ticket, now + 2_002).unwrap();
        state.current.lock().reports.push_back(make_received_report(
            &relation.id,
            frame.revision,
            claimed.reconcile_epoch,
            claimed.claim_seq,
            &live_row,
            now + 60_000,
        ));

        let mut lock_free_during_live_row = false;
        let snapshot = build_supervision_snapshot(&state, app.handle(), now, |_| {
            lock_free_during_live_row = state.current.try_lock().is_some();
            Some(live_row.clone())
        });
        assert!(lock_free_during_live_row);
        assert_eq!(snapshot.reports.len(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn observe_invalidation_and_reconcile_advances_reconcile_epoch() {
        let temp = tempfile::tempdir().unwrap();
        let state = SupervisionState::open(temp.path(), test_host(temp.path())).unwrap();
        state.set_session(Some("session".into()));
        let initial = test_frame(1, "writer", 0);
        let target = anchor_target(initial.value.instances[0].anchor.as_ref().unwrap()).unwrap();
        let relation = state
            .observation
            .bind(
                &initial,
                FollowSelection {
                    pane_id: "pane",
                    agent_id: "codex",
                    pty_session_id: "pty",
                    cli_generation: "7:10",
                    cli_process: TEST_CLI_PROCESS,
                },
                "session",
                "scope",
                "consent",
                1,
            )
            .unwrap();
        state
            .current
            .lock()
            .authorizations
            .insert(relation.id.clone(), test_auth(relation.clone(), target));
        assert_eq!(
            state.observation.store.reconcile_epoch(&relation.id),
            Some(0)
        );

        assert!(state.observe(&test_frame(2, "replacement", 0)).is_some());
        assert_eq!(
            state.observation.store.snapshot()[0].status,
            RelationStatus::NeedsReconcile
        );
        assert_eq!(
            state.observation.store.reconcile_epoch(&relation.id),
            Some(0)
        );

        assert!(state.observe(&test_frame(3, "writer", 0)).is_some());
        assert_eq!(
            state.observation.store.snapshot()[0].status,
            RelationStatus::Active
        );
        assert_eq!(
            state.observation.store.reconcile_epoch(&relation.id),
            Some(1)
        );

        state
            .observation
            .request(&relation.id, "session", 1_000)
            .unwrap();
        let job = state.observation.store.next(3_500).unwrap();
        assert_eq!(job.reconcile_epoch, 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn observe_sample_started_before_follow_keeps_same_cli_report() {
        let temp = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();
        app.manage(test_logged_in_auth_state().await);
        app.manage(test_llm_state(temp.path()));
        let state = SupervisionState::open(temp.path(), test_host(temp.path())).unwrap();
        state.set_session(Some("session".into()));

        let mut frame = test_frame(1, "writer", 0);
        let live_row = frame.value.instances[0].clone();
        frame.value.instances[0]
            .anchor
            .as_mut()
            .unwrap()
            .cli_process = CliProcessEvidence::NotRequested;
        let target = anchor_target(live_row.anchor.as_ref().unwrap()).unwrap();
        let relation = state
            .observation
            .bind(
                &frame,
                FollowSelection {
                    pane_id: "pane",
                    agent_id: "codex",
                    pty_session_id: "pty",
                    cli_generation: "7:10",
                    cli_process: TEST_CLI_PROCESS,
                },
                "session",
                "scope",
                "consent",
                1,
            )
            .unwrap();
        state.current.lock().authorizations.insert(
            relation.id.clone(),
            test_auth(relation.clone(), target.clone()),
        );

        state.observe(&frame);
        assert!(facts_match_consumed_frame(
            &live_row,
            &frame,
            &target,
            state.consumed_revision.load(Ordering::Acquire),
        ));
        let now = monotonic_ms();
        state
            .observation
            .request(&relation.id, "session", now)
            .unwrap();
        let job = state.observation.store.next(now + 2_000).unwrap();
        let ticket = state.observation.store.finish(job, now + 2_001).unwrap();
        let claimed = state.observation.store.claim(ticket, now + 2_002).unwrap();
        state.current.lock().reports.push_back(make_received_report(
            &relation.id,
            frame.revision,
            claimed.reconcile_epoch,
            claimed.claim_seq,
            &live_row,
            now + 60_000,
        ));

        // 本帧在跟进前就复制了采样覆盖。另一 pane 改变仍会使它发布。
        frame.revision += 1;
        let mut other = test_row("other-writer", 1);
        other.pane_id = "other-pane".into();
        frame.value.instances.push(other);
        assert!(state.observe(&frame).is_none());
        let snapshot = build_supervision_snapshot(&state, app.handle(), now, |_| {
            facts_match_consumed_frame(&live_row, &frame, &target, frame.revision)
                .then(|| live_row.clone())
        });
        assert_eq!(snapshot.reports.len(), 1);
        assert_eq!(snapshot.display_revision, "0");

        frame.revision += 1;
        frame.value.instances[0]
            .anchor
            .as_mut()
            .unwrap()
            .cli_process = CliProcessEvidence::Unproven;
        let notice = state.observe(&frame).unwrap();
        assert_eq!(notice.invalidated_report_refs, [relation.id]);
        assert_eq!(notice.display_revision, "1");
        assert!(state.current.lock().reports.is_empty());
        assert!(!facts_match_consumed_frame(
            &live_row,
            &frame,
            &target,
            frame.revision,
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn observe_cli_replacement_invalidates_same_fact_report() {
        let temp = tempfile::tempdir().unwrap();
        let state = SupervisionState::open(temp.path(), test_host(temp.path())).unwrap();
        state.set_session(Some("session".into()));
        let frame = test_frame(1, "writer", 0);
        let target = anchor_target(frame.value.instances[0].anchor.as_ref().unwrap()).unwrap();
        let relation = state
            .observation
            .bind(
                &frame,
                FollowSelection {
                    pane_id: "pane",
                    agent_id: "codex",
                    pty_session_id: "pty",
                    cli_generation: "7:10",
                    cli_process: TEST_CLI_PROCESS,
                },
                "session",
                "scope",
                "consent",
                1,
            )
            .unwrap();
        state
            .current
            .lock()
            .authorizations
            .insert(relation.id.clone(), test_auth(relation.clone(), target));

        let mut observed = test_waiting_frame(2, "writer", 0);
        state.observe(&observed);
        let now = monotonic_ms();
        let job = state.observation.store.next(now + 2_000).unwrap();
        let ticket = state.observation.store.finish(job, now + 2_001).unwrap();
        let claimed = state.observation.store.claim(ticket, now + 2_002).unwrap();
        let report = make_received_report(
            &relation.id,
            2,
            claimed.reconcile_epoch,
            claimed.claim_seq,
            &observed.value.instances[0],
            now + 60_000,
        );
        state.current.lock().reports.push_back(report);

        observed.revision = 3;
        observed.edges.clear();
        assert!(state.observe(&observed).is_none());
        assert_eq!(state.current.lock().reports.len(), 1);

        observed.revision = 4;
        observed.value.instances[0]
            .anchor
            .as_mut()
            .unwrap()
            .cli_process = CliProcessEvidence::Verified(InstanceIdentity {
            pid: 8,
            started_at: 11,
        });
        let notice = state.observe(&observed).unwrap();
        assert_eq!(notice.display_revision, "1");
        assert_eq!(notice.invalidated_report_refs, [relation.id.clone()]);
        let current = state.current.lock();
        assert_eq!(current.display_revision, 1);
        assert!(current.reports.is_empty());
        drop(current);
        assert_eq!(
            state.observation.store.snapshot()[0].status,
            RelationStatus::NeedsReconcile
        );
        assert!(state
            .observation
            .request(&relation.id, "session", now)
            .is_err());

        observed.revision += 1;
        observed.value.instances[0]
            .anchor
            .as_mut()
            .unwrap()
            .cli_process = CliProcessEvidence::NotRequested;
        assert!(state.observe(&observed).is_none());
        assert_eq!(
            state.observation.store.snapshot()[0].status,
            RelationStatus::NeedsReconcile
        );
        observed.revision += 1;
        observed.value.instances[0]
            .anchor
            .as_mut()
            .unwrap()
            .cli_process = CliProcessEvidence::Verified(TEST_CLI_PROCESS);
        assert!(state.observe(&observed).is_some());
        assert_eq!(
            state.observation.store.snapshot()[0].status,
            RelationStatus::Active
        );
    }

    #[test]
    fn lease_chat_report_skips_stale_live_facts_and_reserves_matching_report() {
        let temp = tempfile::tempdir().unwrap();
        let state = SupervisionState::open(temp.path(), test_host(temp.path())).unwrap();
        state.set_session(Some("session".into()));
        let frame = test_frame(1, "writer", 0);
        let target = anchor_target(frame.value.instances[0].anchor.as_ref().unwrap()).unwrap();
        let relation = state
            .observation
            .bind(
                &frame,
                FollowSelection {
                    pane_id: "pane",
                    agent_id: "codex",
                    pty_session_id: "pty",
                    cli_generation: "7:10",
                    cli_process: TEST_CLI_PROCESS,
                },
                "session",
                "scope",
                "consent",
                1,
            )
            .unwrap();
        let auth = test_auth(relation.clone(), target);
        state
            .current
            .lock()
            .authorizations
            .insert(relation.id.clone(), auth.clone());
        state
            .observation
            .request(&relation.id, "session", 1_000)
            .unwrap();
        let job = state.observation.store.next(3_500).unwrap();
        let delivered = state.observation.store.finish(job, 3_501).unwrap();
        let claimed = state.observation.store.claim(delivered, 3_502).unwrap();

        let stale_row = test_row("writer", 0);
        let live_row = test_row("writer", 1);
        let stale_facts = serde_json::to_string(&observation_facts(&stale_row).unwrap()).unwrap();
        let live_facts = serde_json::to_string(&observation_facts(&live_row).unwrap()).unwrap();
        assert_ne!(stale_facts, live_facts);

        let stale_id = Uuid::new_v4();
        let live_id = Uuid::new_v4();
        let expires_ms = monotonic_ms() + 60_000;
        {
            let mut current = state.current.lock();
            current.reports.push_back(ReceivedReport {
                id: stale_id,
                chat_reservation: None,
                relation_id: relation.id.clone(),
                reconcile_epoch: claimed.reconcile_epoch,
                claim_seq: claimed.claim_seq,
                publication: SupervisorReport {
                    instance_ref: relation.id.clone(),
                    task_revision: "1".into(),
                    observation_revision: "1".into(),
                    expires_at_ms: expires_ms,
                    details: ReportDetails {
                        facts: vec![stale_facts],
                        inference: None,
                        blocker: None,
                        next_step: None,
                        user_action: None,
                    },
                },
                expires_ms,
                used_in_chat: false,
            });
            current.reports.push_back(ReceivedReport {
                id: live_id,
                chat_reservation: None,
                relation_id: relation.id.clone(),
                reconcile_epoch: claimed.reconcile_epoch,
                claim_seq: claimed.claim_seq,
                publication: SupervisorReport {
                    instance_ref: relation.id.clone(),
                    task_revision: "1".into(),
                    observation_revision: "1".into(),
                    expires_at_ms: expires_ms,
                    details: ReportDetails {
                        facts: vec![live_facts],
                        inference: None,
                        blocker: None,
                        next_step: None,
                        user_action: None,
                    },
                },
                expires_ms,
                used_in_chat: false,
            });
        }

        let reservation = Arc::new(Uuid::new_v4());
        let mut current = state.current.lock();
        assert_eq!(
            try_reserve_report_candidate(
                &state,
                &mut current,
                &auth,
                Some(auth.coding_revision),
                stale_id,
                &reservation,
                &live_row
            ),
            None
        );
        assert!(!current.reports[0].is_reserved());
        assert_eq!(
            try_reserve_report_candidate(
                &state,
                &mut current,
                &auth,
                Some(auth.coding_revision),
                live_id,
                &reservation,
                &live_row
            ),
            Some(live_id)
        );
        assert!(!current.reports[0].is_reserved());
        assert!(current.reports[1].is_reserved());
    }

    #[test]
    fn verified_strong_instance_cwd_rejects_identity_drift_and_exited_instances() {
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane",
            "codex",
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        let mut base_entry = entry_snapshot(&registry, "pane").unwrap();
        base_entry.observed_instance_generation = Some("7:10".to_string());
        base_entry.screen_writer_epoch = Some("writer-1".to_string());
        base_entry.cwd = Some("/tmp/repo-a".to_string());

        let target = SupervisorTarget {
            device_id: "dev-1".to_string(),
            pane_id: "pane".to_string(),
            agent_id: "codex".to_string(),
            pty_session_id: "pty-1".to_string(),
            cli_generation: "7:10".to_string(),
            writer_registration: "writer-1".to_string(),
            native: None,
        };
        let live_pty = PtyObservationIdentity {
            session_id: "pty-1".to_string(),
            writer_registration: "writer-1".to_string(),
        };

        // 完全匹配且存活 → 接受 cwd。
        assert_eq!(
            verified_strong_instance_cwd(&base_entry, &target, &live_pty).as_deref(),
            Some("/tmp/repo-a")
        );

        // 1) pty_session_id 漂移 → 拒绝。
        let drifted_pty = PtyObservationIdentity {
            session_id: "pty-2".to_string(),
            writer_registration: "writer-1".to_string(),
        };
        assert_eq!(
            verified_strong_instance_cwd(&base_entry, &target, &drifted_pty),
            None
        );

        // 2) live_pty.writer_registration 漂移 → 拒绝。
        let drifted_writer_pty = PtyObservationIdentity {
            session_id: "pty-1".to_string(),
            writer_registration: "writer-2".to_string(),
        };
        assert_eq!(
            verified_strong_instance_cwd(&base_entry, &target, &drifted_writer_pty),
            None
        );

        // 3) cli_generation（observed_instance_generation）漂移 → 拒绝。
        let mut drifted_gen = base_entry.clone();
        drifted_gen.observed_instance_generation = Some("8:11".to_string());
        assert_eq!(
            verified_strong_instance_cwd(&drifted_gen, &target, &live_pty),
            None
        );

        // 4) screen_writer_epoch 漂移 → 拒绝。
        let mut drifted_epoch = base_entry.clone();
        drifted_epoch.screen_writer_epoch = Some("writer-2".to_string());
        assert_eq!(
            verified_strong_instance_cwd(&drifted_epoch, &target, &live_pty),
            None
        );

        // 5) agent_id 漂移 → 拒绝。
        let mut drifted_agent = base_entry.clone();
        drifted_agent.agent_id = "claude-code".to_string();
        assert_eq!(
            verified_strong_instance_cwd(&drifted_agent, &target, &live_pty),
            None
        );

        // 6) Exited 状态 → 拒绝。
        let mut exited = base_entry.clone();
        exited.state = AgentRunState::Exited;
        assert_eq!(
            verified_strong_instance_cwd(&exited, &target, &live_pty),
            None
        );

        // 7) 空白 cwd → 拒绝。
        let mut empty_cwd = base_entry;
        empty_cwd.cwd = Some("   ".to_string());
        assert_eq!(
            verified_strong_instance_cwd(&empty_cwd, &target, &live_pty),
            None
        );
    }

    fn test_llm_state(home: &Path) -> LLMState {
        let home_str = home.to_string_lossy().into_owned();
        let trusted = format!("{home_str}/.kaya");
        let llm = LLMState::new(
            kaya_core::llm::conversation::ConversationStore::new(),
            kaya_core::llm::tool_registry::ToolRegistry::new(),
            Arc::new(tokio::sync::Mutex::new(ScrubLevel::Balanced)),
            trusted.clone(),
            home_str.clone(),
            Arc::new(parking_lot::RwLock::new(
                kaya_core::llm::search_config::SearchProvidersConfig::default(),
            )),
            None,
            kaya_core::llm::policy::PolicyContext {
                home: home_str.clone(),
                cwd: trusted,
                trusted_root: format!("{home_str}/.kaya"),
                restrict_sensitive_reads: false,
            },
            home_str,
            "/bin/zsh".to_string(),
            30,
            65536,
            Arc::new(HashMap::new()),
            kaya_core::pty::TerminalHistoryStore::default(),
            kaya_core::pty::TerminalWriterStore::new(),
            kaya_core::llm::control_grants::new_control_grant_store(),
            kaya_core::llm::config_edit_grants::new_config_edit_grant_store(),
        );
        llm.coordination_coding_mode.store(true, Ordering::SeqCst);
        *llm.coordination_coding_requests.lock().unwrap() = 1;
        llm
    }

    async fn test_logged_in_auth_state() -> AuthState {
        let auth = AuthState::default();
        *auth.snapshot.write().await = Some(crate::auth_state::EntitlementSnapshot {
            user_id: "usr_supervision_test".into(),
            provider: "wechat".into(),
            nickname: Some("tester".into()),
            email: None,
            plan: crate::auth_state::Plan::Monthly,
            status: crate::auth_state::Status::Active,
            has_access: true,
            trial_started_at: None,
            trial_expires_at: None,
            subscription_expires_at: Some(chrono::Utc::now() + chrono::Duration::days(30)),
            verified_at: chrono::Utc::now(),
        });
        auth
    }

    fn test_follow_args(session_id: &str) -> FollowArgs {
        FollowArgs {
            session_id: session_id.into(),
            pane_id: "pane".into(),
            agent_id: "codex".into(),
            pty_session_id: "pty".into(),
            generation: "7:10".into(),
            provider_id: "openai".into(),
            model_id: "gpt-5".into(),
            task: "watch".into(),
            max_tokens: 4096,
            max_nanousd: 1_000_000,
            input_nanousd_per_token: 1,
            output_nanousd_per_token: 1,
            locale: Locale::En,
        }
    }

    fn test_route(route_revision: u64) -> ResolvedCodexRoute {
        ResolvedCodexRoute {
            provider_id: "openai".into(),
            model_id: "gpt-5".into(),
            wire_model: "kaya/openai:gpt-5".into(),
            protocol: Protocol::OpenAiResponses,
            route: EntryRoute::default(),
            route_revision,
            is_limited_adapter: false,
        }
    }

    fn test_budget() -> Arc<SupervisorBudget> {
        SupervisorBudget::new(SupervisorBudgetLimits {
            max_tokens: 4096,
            max_nanousd: 1_000_000,
            max_input_per_attempt: 1024,
            max_output_per_attempt: 1024,
            input_nanousd_per_token: 1,
            output_nanousd_per_token: 1,
        })
        .unwrap()
    }

    fn test_waiting_frame(
        revision: u64,
        writer: &str,
        pending_input: u32,
    ) -> LocalObservationFrame {
        let mut frame = test_frame(revision, writer, pending_input);
        frame.edges.push(ObservationEdge {
            pane_id: "pane".into(),
            agent_id: "codex".into(),
            generation: "7:10".into(),
            writer_registration: writer.into(),
            native: None,
            kind: crate::agent_observation_commands::feed::ObservationEdgeKind::Waiting,
        });
        frame
    }

    #[tokio::test(flavor = "current_thread")]
    async fn follow_rejects_stale_owner_roundtrip_same_session_and_triggers_zero_model_calls() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let temp = tempfile::tempdir().unwrap();
            let app = tauri::test::mock_app();
            app.manage(test_logged_in_auth_state().await);
            app.manage(test_llm_state(temp.path()));

            let state = SupervisionState::open(temp.path(), test_host(temp.path())).unwrap();
            state.set_session(Some("A".into()));
            assert_eq!(state.current.lock().owner_generation, 1);

            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();

            let app_handle = app.handle().clone();
            let state_for_task = state.clone();
            let frame_for_task = Arc::new(test_frame(1, "writer", 0));
            let follow_task = tokio::spawn(async move {
                run_supervision_follow(
                    &app_handle,
                    &state_for_task,
                    test_follow_args("A"),
                    move |_, _| async move {
                        let _ = entered_tx.send(());
                        let _ = release_rx.await;
                        Ok::<_, String>(test_route(1))
                    },
                    |_: &FollowArgs, _: &SupervisionState, _: &ResolvedCodexRoute| {
                        Ok::<_, String>((1024, test_budget()))
                    },
                    move || frame_for_task,
                    |_: &SupervisorTarget| {
                        Some(InstanceIdentity {
                            pid: 7,
                            started_at: 10,
                        })
                    },
                )
                .await
            });

            // 确定性暂停在路由解析 await 中途，然后执行同会话往返 Some("A") -> None -> Some("A")。
            tokio::time::timeout(Duration::from_secs(2), entered_rx)
                .await
                .expect("route resolve should be entered")
                .expect("entered channel");
            state.set_session(None);
            assert_eq!(state.current.lock().owner_generation, 2);
            state.set_session(Some("A".into()));
            assert_eq!(state.current.lock().owner_generation, 3);
            assert_eq!(state.current.lock().session.as_deref(), Some("A"));

            release_tx.send(()).expect("release route resolve");
            let res = follow_task.await.expect("follow task join");
            assert_eq!(res, Err(STALE.to_string()));
            assert!(state.observation.store.snapshot().is_empty());
            assert!(state.current.lock().authorizations.is_empty());

            // 随后喂入 waiting 观察事件并执行 tick，不得调度任何 Supervisor 模型调用。
            state.observe(&test_waiting_frame(2, "writer", 1));
            let now = monotonic_ms();
            let mut dispatched = 0usize;
            state.tick_with_dispatcher_at(app.handle(), now, |_, _, _, _| {
                dispatched += 1;
            });
            state.tick_with_dispatcher_at(
                app.handle(),
                now.saturating_add(kaya_core::supervision::COALESCE_MS + 1_000),
                |_, _, _, _| {
                    dispatched += 1;
                },
            );
            assert_eq!(dispatched, 0);
            assert!(state
                .observation
                .store
                .next(now.saturating_add(kaya_core::supervision::COALESCE_MS + 1_000))
                .is_none());

            // 对照验证：未发生 owner 代际变更时，同一 helper 正常提交绑定并在 observe + tick 后调度模型任务。
            let ok_res = run_supervision_follow(
                app.handle(),
                &state,
                test_follow_args("A"),
                |_, _| async { Ok::<_, String>(test_route(1)) },
                |_: &FollowArgs, _: &SupervisionState, _: &ResolvedCodexRoute| {
                    Ok::<_, String>((1024, test_budget()))
                },
                || Arc::new(test_frame(2, "writer", 1)),
                |_: &SupervisorTarget| {
                    Some(InstanceIdentity {
                        pid: 7,
                        started_at: 10,
                    })
                },
            )
            .await;
            assert_eq!(ok_res, Ok(()));
            assert_eq!(state.observation.store.snapshot().len(), 1);
            {
                let current = state.current.lock();
                assert_eq!(current.authorizations.len(), 1);
                let auth = current.authorizations.values().next().unwrap();
                assert_eq!(auth.owner_generation, 3);
            }
            state.observe(&test_waiting_frame(3, "writer", 2));
            let now_after_bind = monotonic_ms();
            state.tick_with_dispatcher_at(
                app.handle(),
                now_after_bind.saturating_add(kaya_core::supervision::COALESCE_MS + 1_000),
                |_, _, _, _| {
                    dispatched += 1;
                },
            );
            assert_eq!(dispatched, 1);
        })
        .await
        .expect("stale owner roundtrip test timed out");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn follow_pins_owner_generation_before_first_await_and_rejects_mismatch_or_shutdown() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let temp = tempfile::tempdir().unwrap();
            let app = tauri::test::mock_app();
            app.manage(test_logged_in_auth_state().await);
            app.manage(test_llm_state(temp.path()));

            let state = SupervisionState::open(temp.path(), test_host(temp.path())).unwrap();

            // 1. 进入首个 await 前即校验 owner 会话，不匹配时直接返回 supervision_stale，绝不触发路由解析。
            let route_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let route_called_c = route_called.clone();
            let mismatch_res = run_supervision_follow(
                app.handle(),
                &state,
                test_follow_args("A"),
                move |_, _| {
                    route_called_c.store(true, Ordering::SeqCst);
                    async { Ok::<_, String>(test_route(1)) }
                },
                |_: &FollowArgs, _: &SupervisionState, _: &ResolvedCodexRoute| {
                    Ok::<_, String>((1024, test_budget()))
                },
                || Arc::new(test_frame(1, "writer", 0)),
                |_: &SupervisorTarget| {
                    Some(InstanceIdentity {
                        pid: 7,
                        started_at: 10,
                    })
                },
            )
            .await;
            assert_eq!(mismatch_res, Err(STALE.to_string()));
            assert!(!route_called.load(Ordering::SeqCst));

            // 2. 暂停在首个 await（require_login）窗口内发生 Some("A") -> None -> Some("A")，提交必拒绝。
            state.set_session(Some("A".into()));
            let auth_state = app.state::<AuthState>();
            let write_guard = auth_state.snapshot.write().await;

            let app_handle = app.handle().clone();
            let state_login = state.clone();
            let login_task = tokio::spawn(async move {
                run_supervision_follow(
                    &app_handle,
                    &state_login,
                    test_follow_args("A"),
                    |_, _| async { Ok::<_, String>(test_route(1)) },
                    |_: &FollowArgs, _: &SupervisionState, _: &ResolvedCodexRoute| {
                        Ok::<_, String>((1024, test_budget()))
                    },
                    || Arc::new(test_frame(1, "writer", 0)),
                    |_: &SupervisorTarget| {
                        Some(InstanceIdentity {
                            pid: 7,
                            started_at: 10,
                        })
                    },
                )
                .await
            });
            // 让 spawned task 执行到 require_login 的 snapshot.read().await 处挂起（owner_generation 已钉死）。
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(10)).await;
            state.set_session(None);
            state.set_session(Some("A".into()));
            drop(write_guard);

            let login_res = login_task.await.expect("login race task join");
            assert_eq!(login_res, Err(STALE.to_string()));
            assert!(state.observation.store.snapshot().is_empty());
            assert!(state.current.lock().authorizations.is_empty());

            // 3. await 中途发生 shutdown -> set_session(Some("A"))，同样因 owner_generation 递增被拒绝。
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let app_handle = app.handle().clone();
            let state_shutdown = state.clone();
            let shutdown_task = tokio::spawn(async move {
                run_supervision_follow(
                    &app_handle,
                    &state_shutdown,
                    test_follow_args("A"),
                    move |_, _| async move {
                        let _ = entered_tx.send(());
                        let _ = release_rx.await;
                        Ok::<_, String>(test_route(1))
                    },
                    |_: &FollowArgs, _: &SupervisionState, _: &ResolvedCodexRoute| {
                        Ok::<_, String>((1024, test_budget()))
                    },
                    || Arc::new(test_frame(1, "writer", 0)),
                    |_: &SupervisorTarget| {
                        Some(InstanceIdentity {
                            pid: 7,
                            started_at: 10,
                        })
                    },
                )
                .await
            });
            tokio::time::timeout(Duration::from_secs(2), entered_rx)
                .await
                .expect("shutdown test route entered")
                .expect("entered channel");
            let gen_before_shutdown = state.current.lock().owner_generation;
            state.shutdown();
            assert_eq!(
                state.current.lock().owner_generation,
                gen_before_shutdown.wrapping_add(1)
            );
            state.set_session(Some("A".into()));
            release_tx.send(()).expect("release shutdown test");

            let shutdown_res = shutdown_task.await.expect("shutdown task join");
            assert_eq!(shutdown_res, Err(STALE.to_string()));
            assert!(state.observation.store.snapshot().is_empty());
            assert!(state.current.lock().authorizations.is_empty());
        })
        .await
        .expect("pre-await and shutdown generation test timed out");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn defense_in_depth_gates_reject_mismatched_owner_generation_and_stale_arc() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let temp = tempfile::tempdir().unwrap();
            let gw_home = temp.path().join("gw-home");
            std::fs::create_dir_all(&gw_home).unwrap();
            let gw = GatewayTauriState::new(gw_home, "com.kaya.test.supervision.gates".into());
            gw.start_live_listener_for_test().await.unwrap();
            let route_rev = gw.consumer_bridge().snapshot_revision();

            let app = tauri::test::mock_app();
            app.manage(test_logged_in_auth_state().await);
            app.manage(test_llm_state(temp.path()));
            app.manage(gw);

            let state = SupervisionState::open(temp.path(), test_host(temp.path())).unwrap();
            state.set_session(Some("A".into()));
            let frame = test_frame(1, "writer", 0);
            let target = anchor_target(frame.value.instances[0].anchor.as_ref().unwrap()).unwrap();
            let relation = state
                .observation
                .bind(
                    &frame,
                    FollowSelection {
                        pane_id: "pane",
                        agent_id: "codex",
                        pty_session_id: "pty",
                        cli_generation: "7:10",
                        cli_process: TEST_CLI_PROCESS,
                    },
                    "A",
                    "scope",
                    "consent",
                    1,
                )
                .unwrap();
            let auth_v1 = test_auth_with_generation(relation.clone(), target.clone(), 1, route_rev);
            state
                .current
                .lock()
                .authorizations
                .insert(relation.id.clone(), auth_v1.clone());

            // 匹配时快速授权与 current_auth 均放行。
            assert!(state.fast_auth_valid(app.handle(), &state.current.lock(), &auth_v1));
            assert!(state.current_auth(app.handle(), &auth_v1));

            // owner_generation 不匹配时，四条纵深防御闸口一律拒绝。
            state.current.lock().owner_generation = 2;
            assert!(!state.fast_auth_valid(app.handle(), &state.current.lock(), &auth_v1));
            assert!(!state.current_auth(app.handle(), &auth_v1));
            assert!(state
                .with_authorization_gate(
                    app.handle(),
                    &mut state.current.lock(),
                    &auth_v1,
                    |_, _| true,
                )
                .is_none());
            state.record_job_failure(app.handle(), &auth_v1, "supervision_report_failed");
            assert!(state.current.lock().failures.is_empty());

            // 恢复 owner_generation=1 但同 relation_id 换成新 Arc 时，旧 Arc 失败回写不得污染 failures。
            state.current.lock().owner_generation = 1;
            let auth_v2 = test_auth_with_generation(relation.clone(), target, 1, route_rev);
            state
                .current
                .lock()
                .authorizations
                .insert(relation.id.clone(), auth_v2.clone());
            state.record_job_failure(app.handle(), &auth_v1, "supervision_report_failed");
            assert!(state.current.lock().failures.is_empty());
            state.record_job_failure(app.handle(), &auth_v2, "supervision_report_failed");
            assert_eq!(
                state.current.lock().failures.get(&relation.id).copied(),
                Some("supervision_report_failed")
            );

            app.state::<GatewayTauriState>()
                .stop_live_listener_for_test()
                .await;
        })
        .await
        .expect("defense-in-depth gates test timed out");
    }

    fn make_received_report(
        relation_id: &str,
        observation_revision: u64,
        reconcile_epoch: u64,
        claim_seq: u64,
        row: &FeedInstance,
        expires_ms: u64,
    ) -> ReceivedReport {
        let facts = serde_json::to_string(&observation_facts(row).unwrap()).unwrap();
        ReceivedReport {
            id: Uuid::new_v4(),
            chat_reservation: None,
            relation_id: relation_id.to_owned(),
            reconcile_epoch,
            claim_seq,
            publication: SupervisorReport {
                instance_ref: relation_id.to_owned(),
                task_revision: "1".into(),
                observation_revision: observation_revision.to_string(),
                expires_at_ms: expires_ms,
                details: ReportDetails {
                    facts: vec![facts],
                    inference: Some("summary".into()),
                    blocker: None,
                    next_step: None,
                    user_action: None,
                },
            },
            expires_ms,
            used_in_chat: false,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn report_claim_eviction_notifies_before_post_claim_work() {
        let temp = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();
        app.manage(test_logged_in_auth_state().await);
        app.manage(test_llm_state(temp.path()));
        let state = SupervisionState::open(temp.path(), test_host(temp.path())).unwrap();
        state.set_session(Some("session".into()));
        let frame = test_frame(1, "writer", 0);
        let row = &frame.value.instances[0];
        let target = anchor_target(row.anchor.as_ref().unwrap()).unwrap();
        let relation = state
            .observation
            .bind(
                &frame,
                FollowSelection {
                    pane_id: "pane",
                    agent_id: "codex",
                    pty_session_id: "pty",
                    cli_generation: "7:10",
                    cli_process: TEST_CLI_PROCESS,
                },
                "session",
                "scope",
                "consent",
                1,
            )
            .unwrap();
        let now = monotonic_ms();
        state
            .observation
            .request(&relation.id, "session", now)
            .unwrap();
        let job = state.observation.store.next(now + 2_000).unwrap();
        let ticket = state.observation.store.finish(job, now + 2_001).unwrap();
        let claimed = state.observation.store.claim(ticket, now + 2_002).unwrap();
        let expires = now + 60_000;
        let report = make_received_report(
            &relation.id,
            1,
            claimed.reconcile_epoch,
            claimed.claim_seq,
            row,
            expires,
        );
        let reservation = Arc::new(Uuid::new_v4());
        let mut reserved = make_received_report("reserved", 1, 0, 0, row, expires);
        reserved.chat_reservation = Some(Arc::downgrade(&reservation));
        {
            let mut current = state.current.lock();
            current
                .authorizations
                .insert(relation.id.clone(), test_auth(relation.clone(), target));
            current.reports.push_back(reserved);
            current.reports.push_back(report);
            for index in 2..REPORT_LIMIT {
                current.reports.push_back(make_received_report(
                    &format!("filler-{index}"),
                    1,
                    0,
                    0,
                    row,
                    expires,
                ));
            }
        }
        let old = build_supervision_snapshot(&state, app.handle(), now, |_| Some(row.clone()));
        assert_eq!(old.reports[0].report.instance_ref, relation.id);

        let notices = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        app.listen(UPDATED, {
            let state = state.clone();
            let notices = notices.clone();
            move |event| {
                assert!(
                    state.current.try_lock().is_some(),
                    "emit must release Current"
                );
                notices
                    .lock()
                    .push(serde_json::from_str(event.payload()).unwrap());
            }
        });
        let incoming = make_received_report("incoming", 2, 0, 0, row, expires);
        state
            .publish_report_claim(app.handle(), |current, evict| {
                ((), Some(current.insert_report(incoming, evict)))
            })
            .unwrap();

        // 与真实调用方相同，直到 publish_report_claim 返回才开始后续工作。
        let current = state.current.lock();
        assert_eq!(current.reports.len(), REPORT_LIMIT);
        assert!(current.reports.front().unwrap().is_reserved());
        assert!(current
            .reports
            .iter()
            .all(|report| report.relation_id != relation.id));
        let next_revision = old.display_revision.parse::<u64>().unwrap() + 1;
        let expected_notice = [serde_json::json!({
            "display_revision": next_revision.to_string(),
            "invalidated_report_refs": [relation.id],
        })];
        assert_eq!(
            (current.display_revision, notices.lock().as_slice()),
            (next_revision, expected_notice.as_slice()),
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn supervision_snapshot_filters_out_reports_with_stale_facts_or_post_gap_revocation() {
        let temp = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();
        app.manage(test_logged_in_auth_state().await);
        app.manage(test_llm_state(temp.path()));

        let state = SupervisionState::open(temp.path(), test_host(temp.path())).unwrap();
        state.set_session(Some("session".into()));
        let frame = test_frame(1, "writer", 0);
        let target = anchor_target(frame.value.instances[0].anchor.as_ref().unwrap()).unwrap();
        let relation = state
            .observation
            .bind(
                &frame,
                FollowSelection {
                    pane_id: "pane",
                    agent_id: "codex",
                    pty_session_id: "pty",
                    cli_generation: "7:10",
                    cli_process: TEST_CLI_PROCESS,
                },
                "session",
                "scope",
                "consent",
                1,
            )
            .unwrap();
        let auth = test_auth(relation.clone(), target.clone());
        state
            .current
            .lock()
            .authorizations
            .insert(relation.id.clone(), auth);

        assert!(state.observe(&test_waiting_frame(2, "writer", 0)).is_none());
        let now = monotonic_ms();
        let job = state
            .observation
            .store
            .next(now.saturating_add(kaya_core::supervision::COALESCE_MS + 1_000))
            .unwrap();
        let ticket = state
            .observation
            .store
            .finish(
                job,
                now.saturating_add(kaya_core::supervision::COALESCE_MS + 1_001),
            )
            .unwrap();
        let claimed = state
            .observation
            .store
            .claim(
                ticket,
                now.saturating_add(kaya_core::supervision::COALESCE_MS + 1_002),
            )
            .unwrap();

        let matching_row = test_row("writer", 0);
        let drifted_row = test_row("writer", 1);
        let expires_ms = now + 60_000;
        let report = make_received_report(
            &relation.id,
            2,
            claimed.reconcile_epoch,
            claimed.claim_seq,
            &matching_row,
            expires_ms,
        );
        state.current.lock().reports.push_back(report);

        // 记忆提交闭包必须在报告身份、事实和撤销代次仍有效时才被执行。
        let try_commit = |row: &FeedInstance| {
            let current = state.current.lock();
            let auth = current.authorizations.get(&relation.id).unwrap();
            let report = current.reports.back().unwrap();
            let mut writes = 0;
            let result = with_report_if_current(
                &state,
                current.session.as_deref(),
                current.owner_generation,
                &current.authorizations,
                Some(auth.coding_revision),
                auth,
                report,
                LiveRowEvidence::Required(Some(row)),
                now,
                || {
                    writes += 1;
                },
            );
            assert_eq!(writes, usize::from(result.is_some()));
            result.is_some()
        };
        assert!(try_commit(&matching_row));
        assert!(!try_commit(&drifted_row));

        // 实时事实匹配且未被撤销时，展示出口正常返回报告。
        let fresh =
            build_supervision_snapshot(&state, app.handle(), now, |_| Some(matching_row.clone()));
        assert_eq!(fresh.reports.len(), 1);

        // 目标仍存活但实时事实已漂移：展示出口必须过滤该陈旧报告。
        let stale_facts =
            build_supervision_snapshot(&state, app.handle(), now, |_| Some(drifted_row.clone()));
        assert!(stale_facts.reports.is_empty());
        let mut replacement_cli = matching_row.clone();
        replacement_cli.anchor.as_mut().unwrap().cli_process =
            CliProcessEvidence::Verified(InstanceIdentity {
                pid: 9,
                started_at: 11,
            });
        assert!(exact_row(&replacement_cli, &target));
        assert!(!try_commit(&replacement_cli));
        let replaced = build_supervision_snapshot(&state, app.handle(), now, |_| {
            Some(replacement_cli.clone())
        });
        assert!(replaced.reports.is_empty());

        // 观察缺口撤销报告资格后，即便实时事实未变且目标仍存活，展示出口也必须过滤该报告。
        state
            .observation
            .store
            .revoke_reports(&relation.id, &relation.owner, &target);
        assert!(!try_commit(&matching_row));
        let post_gap =
            build_supervision_snapshot(&state, app.handle(), now, |_| Some(matching_row.clone()));
        assert!(post_gap.reports.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn observe_gap_with_unchanged_facts_prunes_stale_report_emits_change_and_blocks_chat_lease(
    ) {
        tokio::time::timeout(Duration::from_secs(5), async {
            let temp = tempfile::tempdir().unwrap();
            let gw_home = temp.path().join("gw-home");
            std::fs::create_dir_all(&gw_home).unwrap();
            let gw = GatewayTauriState::new(gw_home, "com.kaya.test.supervision.gap".into());
            gw.start_live_listener_for_test().await.unwrap();
            let route_rev = gw.consumer_bridge().snapshot_revision();

            let app = tauri::test::mock_app();
            app.manage(test_logged_in_auth_state().await);
            app.manage(test_llm_state(temp.path()));
            app.manage(gw);

            let state = SupervisionState::open(temp.path(), test_host(temp.path())).unwrap();
            state.set_session(Some("session".into()));
            let initial = test_frame(1, "writer", 0);
            let target =
                anchor_target(initial.value.instances[0].anchor.as_ref().unwrap()).unwrap();
            let relation = state
                .observation
                .bind(
                    &initial,
                    FollowSelection {
                        pane_id: "pane",
                        agent_id: "codex",
                        pty_session_id: "pty",
                        cli_generation: "7:10",
                        cli_process: TEST_CLI_PROCESS,
                    },
                    "session",
                    "scope",
                    "consent",
                    1,
                )
                .unwrap();
            let auth = test_auth_with_generation(relation.clone(), target, 1, route_rev);
            state
                .current
                .lock()
                .authorizations
                .insert(relation.id.clone(), auth.clone());

            state.observe(&test_waiting_frame(2, "writer", 0));
            let now = monotonic_ms();
            let job = state
                .observation
                .store
                .next(now.saturating_add(kaya_core::supervision::COALESCE_MS + 1_000))
                .unwrap();
            let ticket = state
                .observation
                .store
                .finish(
                    job,
                    now.saturating_add(kaya_core::supervision::COALESCE_MS + 1_001),
                )
                .unwrap();
            let claimed = state
                .observation
                .store
                .claim(
                    ticket,
                    now.saturating_add(kaya_core::supervision::COALESCE_MS + 1_002),
                )
                .unwrap();

            let live_row = test_row("writer", 0);
            let expires_ms = now + 60_000;
            let report = make_received_report(
                &relation.id,
                2,
                claimed.reconcile_epoch,
                claimed.claim_seq,
                &live_row,
                expires_ms,
            );
            let report_id = report.id;
            state.current.lock().reports.push_back(report);

            // 缺口前：展示出口可见，且 Chat 租约可预留并处于有效在途授权态。
            assert_eq!(
                build_supervision_snapshot(&state, app.handle(), now, |_| Some(live_row.clone()))
                    .reports
                    .len(),
                1
            );
            let reservation = Arc::new(Uuid::new_v4());
            {
                let mut current = state.current.lock();
                assert_eq!(
                    try_reserve_report_candidate(
                        &state,
                        &mut current,
                        &auth,
                        Some(auth.coding_revision),
                        report_id,
                        &reservation,
                        &live_row,
                    ),
                    Some(report_id)
                );
            }
            let lease = ChatContextLease {
                state: state.clone(),
                app: app.handle().clone(),
                report_id,
                reservation,
            };
            assert!(lease.is_inflight_authorized());

            // 收到同 revision 且事实完全未变化的 gap 帧：必须立刻裁剪陈旧报告、返回 changed=true 以触发 UI 刷新，并阻断已签发租约。
            let mut gap_frame = test_frame(2, "writer", 0);
            gap_frame.gap = true;
            assert!(state.observe(&gap_frame).is_some());
            assert!(state.current.lock().reports.is_empty());
            assert!(!lease.is_inflight_authorized());
            assert!(
                build_supervision_snapshot(&state, app.handle(), monotonic_ms(), |_| {
                    Some(live_row.clone())
                })
                .reports
                .is_empty()
            );

            // 即便旧报告副本重新进入列表，Chat 注入预留与展示出口也均保持拒绝。
            let replayed = make_received_report(
                &relation.id,
                2,
                claimed.reconcile_epoch,
                claimed.claim_seq,
                &live_row,
                monotonic_ms() + 60_000,
            );
            let replayed_id = replayed.id;
            state.current.lock().reports.push_back(replayed);
            let retry_reservation = Arc::new(Uuid::new_v4());
            assert_eq!(
                try_reserve_report_candidate(
                    &state,
                    &mut state.current.lock(),
                    &auth,
                    Some(auth.coding_revision),
                    replayed_id,
                    &retry_reservation,
                    &live_row,
                ),
                None
            );
            assert!(
                build_supervision_snapshot(&state, app.handle(), monotonic_ms(), |_| {
                    Some(live_row.clone())
                })
                .reports
                .is_empty()
            );

            app.state::<GatewayTauriState>()
                .stop_live_listener_for_test()
                .await;
        })
        .await
        .expect("observe gap unchanged facts test timed out");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reconcile_with_unchanged_facts_blocks_old_report_display_and_chat_injection() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let temp = tempfile::tempdir().unwrap();
            let gw_home = temp.path().join("gw-home");
            std::fs::create_dir_all(&gw_home).unwrap();
            let gw = GatewayTauriState::new(gw_home, "com.kaya.test.supervision.reconcile".into());
            gw.start_live_listener_for_test().await.unwrap();
            let route_rev = gw.consumer_bridge().snapshot_revision();

            let app = tauri::test::mock_app();
            app.manage(test_logged_in_auth_state().await);
            app.manage(test_llm_state(temp.path()));
            app.manage(gw);

            let state = SupervisionState::open(temp.path(), test_host(temp.path())).unwrap();
            state.set_session(Some("session".into()));
            let initial = test_frame(1, "writer", 0);
            let target =
                anchor_target(initial.value.instances[0].anchor.as_ref().unwrap()).unwrap();
            let relation = state
                .observation
                .bind(
                    &initial,
                    FollowSelection {
                        pane_id: "pane",
                        agent_id: "codex",
                        pty_session_id: "pty",
                        cli_generation: "7:10",
                        cli_process: TEST_CLI_PROCESS,
                    },
                    "session",
                    "scope",
                    "consent",
                    1,
                )
                .unwrap();
            let auth = test_auth_with_generation(relation.clone(), target, 1, route_rev);
            state
                .current
                .lock()
                .authorizations
                .insert(relation.id.clone(), auth.clone());

            state.observe(&test_waiting_frame(2, "writer", 0));
            let now = monotonic_ms();
            let job1 = state
                .observation
                .store
                .next(now.saturating_add(kaya_core::supervision::COALESCE_MS + 1_000))
                .unwrap();
            let ticket1 = state
                .observation
                .store
                .finish(
                    job1,
                    now.saturating_add(kaya_core::supervision::COALESCE_MS + 1_001),
                )
                .unwrap();
            let claimed1 = state
                .observation
                .store
                .claim(
                    ticket1,
                    now.saturating_add(kaya_core::supervision::COALESCE_MS + 1_002),
                )
                .unwrap();
            assert_eq!(claimed1.reconcile_epoch, 0);

            let live_row = test_row("writer", 0);
            let expires_ms = now + 60_000;
            let pre_reconcile = make_received_report(
                &relation.id,
                2,
                claimed1.reconcile_epoch,
                claimed1.claim_seq,
                &live_row,
                expires_ms,
            );
            state.current.lock().reports.push_back(pre_reconcile);
            assert_eq!(
                build_supervision_snapshot(&state, app.handle(), now, |_| Some(live_row.clone()))
                    .reports
                    .len(),
                1
            );

            // 目标暂时失配进入 NeedsReconcile，随后以相同锚点和未变化的事实对账恢复 Active（reconcile_epoch=1）。
            assert!(state.observe(&test_frame(3, "replacement", 0)).is_some());
            assert!(state.current.lock().reports.is_empty());
            assert!(state.observe(&test_frame(4, "writer", 0)).is_some());
            assert_eq!(
                state.observation.store.snapshot()[0].status,
                RelationStatus::Active
            );
            assert_eq!(
                state.observation.store.reconcile_epoch(&relation.id),
                Some(1)
            );

            // 即使旧报告仍在列表中，对账后展示出口、Chat 预留和在途租约均必须拒绝它。
            let stale_after_reconcile = make_received_report(
                &relation.id,
                2,
                claimed1.reconcile_epoch,
                claimed1.claim_seq,
                &live_row,
                monotonic_ms() + 60_000,
            );
            let stale_id = stale_after_reconcile.id;
            let lease_reservation = Arc::new(Uuid::new_v4());
            {
                let mut current = state.current.lock();
                current.reports.push_back(stale_after_reconcile);
            }
            assert!(
                build_supervision_snapshot(&state, app.handle(), monotonic_ms(), |_| {
                    Some(live_row.clone())
                })
                .reports
                .is_empty()
            );
            assert_eq!(
                try_reserve_report_candidate(
                    &state,
                    &mut state.current.lock(),
                    &auth,
                    Some(auth.coding_revision),
                    stale_id,
                    &lease_reservation,
                    &live_row,
                ),
                None
            );
            {
                let mut current = state.current.lock();
                current.reports[0].chat_reservation = Some(Arc::downgrade(&lease_reservation));
            }
            let stale_lease = ChatContextLease {
                state: state.clone(),
                app: app.handle().clone(),
                report_id: stale_id,
                reservation: lease_reservation,
            };
            assert!(!stale_lease.is_inflight_authorized());

            // 对账后完成一次新认领：展示出口与 Chat 注入仅放行新代际报告，旧报告持续被拦截。
            let req_now = monotonic_ms();
            state
                .observation
                .request(&relation.id, "session", req_now)
                .unwrap();
            let job2 = state
                .observation
                .store
                .next(req_now.saturating_add(kaya_core::supervision::COALESCE_MS + 1_000))
                .unwrap();
            assert_eq!(job2.reconcile_epoch, 1);
            let ticket2 = state
                .observation
                .store
                .finish(
                    job2,
                    req_now.saturating_add(kaya_core::supervision::COALESCE_MS + 1_001),
                )
                .unwrap();
            let claimed2 = state
                .observation
                .store
                .claim(
                    ticket2,
                    req_now.saturating_add(kaya_core::supervision::COALESCE_MS + 1_002),
                )
                .unwrap();
            assert_eq!(claimed2.reconcile_epoch, 1);
            let fresh_report = make_received_report(
                &relation.id,
                4,
                claimed2.reconcile_epoch,
                claimed2.claim_seq,
                &live_row,
                monotonic_ms() + 60_000,
            );
            let fresh_id = fresh_report.id;
            state.current.lock().reports.push_back(fresh_report);

            let snapshot = build_supervision_snapshot(&state, app.handle(), monotonic_ms(), |_| {
                Some(live_row.clone())
            });
            assert_eq!(snapshot.reports.len(), 1);
            assert_eq!(snapshot.reports[0].report.observation_revision, "4");
            let wire = serde_json::to_value(snapshot).unwrap();
            assert_eq!(wire["reports"][0]["observation_revision"], "4");
            assert_eq!(wire["reports"][0]["display_facts"]["source"], "screen_only");
            assert!(wire["reports"][0]["display_facts"]["activity"].is_string());

            let fresh_reservation = Arc::new(Uuid::new_v4());
            {
                let mut current = state.current.lock();
                assert_eq!(
                    try_reserve_report_candidate(
                        &state,
                        &mut current,
                        &auth,
                        Some(auth.coding_revision),
                        stale_id,
                        &fresh_reservation,
                        &live_row,
                    ),
                    None
                );
                assert_eq!(
                    try_reserve_report_candidate(
                        &state,
                        &mut current,
                        &auth,
                        Some(auth.coding_revision),
                        fresh_id,
                        &fresh_reservation,
                        &live_row,
                    ),
                    Some(fresh_id)
                );
            }

            app.state::<GatewayTauriState>()
                .stop_live_listener_for_test()
                .await;
        })
        .await
        .expect("reconcile unchanged facts test timed out");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn supervision_snapshot_deferred_report_wakes_on_next_matching_observe_and_clears_on_invalidation(
    ) {
        let temp = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();
        app.manage(test_logged_in_auth_state().await);
        app.manage(test_llm_state(temp.path()));
        let state = SupervisionState::open(temp.path(), test_host(temp.path())).unwrap();
        state.set_session(Some("session".into()));

        let frame = test_frame(1, "writer", 0);
        let live_row = frame.value.instances[0].clone();
        let target = anchor_target(live_row.anchor.as_ref().unwrap()).unwrap();
        let relation = state
            .observation
            .bind(
                &frame,
                FollowSelection {
                    pane_id: "pane",
                    agent_id: "codex",
                    pty_session_id: "pty",
                    cli_generation: "7:10",
                    cli_process: TEST_CLI_PROCESS,
                },
                "session",
                "scope",
                "consent",
                1,
            )
            .unwrap();
        state.current.lock().authorizations.insert(
            relation.id.clone(),
            test_auth(relation.clone(), target.clone()),
        );
        state.observe(&frame);
        let now = monotonic_ms();
        state
            .observation
            .request(&relation.id, "session", now)
            .unwrap();
        let job = state.observation.store.next(now + 2_000).unwrap();
        let ticket = state.observation.store.finish(job, now + 2_001).unwrap();
        let claimed = state.observation.store.claim(ticket, now + 2_002).unwrap();
        state.current.lock().reports.push_back(make_received_report(
            &relation.id,
            frame.revision,
            claimed.reconcile_epoch,
            claimed.claim_seq,
            &live_row,
            now + 60_000,
        ));

        let missed = build_supervision_snapshot(&state, app.handle(), now, |_| None);
        assert!(missed.reports.is_empty());
        assert!(state.snapshot_report_deferred.load(Ordering::Acquire));

        let woke = state.observe(&frame);
        assert!(woke.is_some());
        assert!(!state.snapshot_report_deferred.load(Ordering::Acquire));
        assert!(state.observe(&frame).is_none());

        let missed_again = build_supervision_snapshot(&state, app.handle(), now, |_| None);
        assert!(missed_again.reports.is_empty());
        assert!(state.snapshot_report_deferred.load(Ordering::Acquire));

        let mut drifted = test_frame(2, "writer", 0);
        drifted.value.instances[0]
            .anchor
            .as_mut()
            .unwrap()
            .cli_process = CliProcessEvidence::Unproven;
        let invalidated = state.observe(&drifted).unwrap();
        assert_eq!(invalidated.invalidated_report_refs, [relation.id]);
        assert!(state.current.lock().reports.is_empty());
        assert!(!state.snapshot_report_deferred.load(Ordering::Acquire));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn supervision_snapshot_retry_recovers_from_transient_live_row_miss() {
        let temp = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();
        app.manage(test_logged_in_auth_state().await);
        app.manage(test_llm_state(temp.path()));
        let state = SupervisionState::open(temp.path(), test_host(temp.path())).unwrap();
        state.set_session(Some("session".into()));

        let frame = test_frame(1, "writer", 0);
        let live_row = frame.value.instances[0].clone();
        let target = anchor_target(live_row.anchor.as_ref().unwrap()).unwrap();
        let relation = state
            .observation
            .bind(
                &frame,
                FollowSelection {
                    pane_id: "pane",
                    agent_id: "codex",
                    pty_session_id: "pty",
                    cli_generation: "7:10",
                    cli_process: TEST_CLI_PROCESS,
                },
                "session",
                "scope",
                "consent",
                1,
            )
            .unwrap();
        state.current.lock().authorizations.insert(
            relation.id.clone(),
            test_auth(relation.clone(), target.clone()),
        );
        state.observe(&frame);
        let now = monotonic_ms();
        state
            .observation
            .request(&relation.id, "session", now)
            .unwrap();
        let job = state.observation.store.next(now + 2_000).unwrap();
        let ticket = state.observation.store.finish(job, now + 2_001).unwrap();
        let claimed = state.observation.store.claim(ticket, now + 2_002).unwrap();
        state.current.lock().reports.push_back(make_received_report(
            &relation.id,
            frame.revision,
            claimed.reconcile_epoch,
            claimed.claim_seq,
            &live_row,
            now + 60_000,
        ));

        let mut attempts = 0usize;
        let snapshot = snapshot_with_retry(&state, app.handle(), |_| {
            attempts += 1;
            (attempts >= 2).then(|| live_row.clone())
        })
        .await;
        assert_eq!(attempts, 2);
        assert_eq!(snapshot.reports.len(), 1);
        assert!(!state.snapshot_report_deferred.load(Ordering::Acquire));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_job_terminal_failures_record_issue_and_emit_updated() {
        tokio::time::timeout(Duration::from_secs(5), async {
            use std::sync::atomic::AtomicUsize;

            struct TestJobGate<'a> {
                valid: bool,
                row: Option<FeedInstance>,
                on_gate: Option<&'a (dyn Fn() + Sync)>,
            }
            impl JobGate for TestJobGate<'_> {
                fn validate_job(&self, _auth: &Arc<Authorization>, _job: &SupervisorJob) -> bool {
                    self.valid
                }
                fn with_gate<Out>(
                    &self,
                    current: &mut Current,
                    _auth: &Arc<Authorization>,
                    commit: impl FnOnce(&mut Current, &FeedInstance) -> Out,
                ) -> Option<Out> {
                    if let Some(cb) = self.on_gate {
                        cb();
                    }
                    self.row.as_ref().map(|row| commit(current, row))
                }
            }

            let temp = tempfile::tempdir().unwrap();
            let gw_home = temp.path().join("gw");
            std::fs::create_dir_all(&gw_home).unwrap();
            let gw = GatewayTauriState::new(gw_home, "com.kaya.test.supervision.failures".into());
            gw.start_live_listener_for_test().await.unwrap();
            let route_rev = gw.consumer_bridge().snapshot_revision();

            let app = tauri::test::mock_app();
            app.manage(test_logged_in_auth_state().await);
            app.manage(test_llm_state(temp.path()));
            app.manage(gw);

            let updated_count = Arc::new(AtomicUsize::new(0));
            let updated_count_cb = Arc::clone(&updated_count);
            let _listener = app.listen(UPDATED, move |_| {
                updated_count_cb.fetch_add(1, Ordering::SeqCst);
            });

            let state = SupervisionState::open(temp.path(), test_host(temp.path())).unwrap();
            state.set_session(Some("session".into()));
            let frame = test_frame(1, "writer", 0);
            let live_row = frame.value.instances[0].clone();
            let target = anchor_target(live_row.anchor.as_ref().unwrap()).unwrap();
            let relation = state
                .observation
                .bind(
                    &frame,
                    FollowSelection {
                        pane_id: "pane",
                        agent_id: "codex",
                        pty_session_id: "pty",
                        cli_generation: "7:10",
                        cli_process: TEST_CLI_PROCESS,
                    },
                    "session",
                    "scope",
                    "consent",
                    1,
                )
                .unwrap();
            let auth = test_auth_with_generation(relation.clone(), target.clone(), 1, route_rev);
            state
                .current
                .lock()
                .authorizations
                .insert(relation.id.clone(), auth.clone());
            let facts = observation_facts(&live_row).unwrap();
            let ok_report = || {
                Ok(SupervisorModelReport {
                    details: ReportDetails {
                        facts: vec![],
                        inference: Some("summary".into()),
                        blocker: None,
                        next_step: None,
                        user_action: None,
                    },
                    facts: facts.clone(),
                })
            };

            // 1a. !job_valid 且未过期（abandon 重新入队）→ 不写 failures。
            let now = monotonic_ms();
            state
                .observation
                .store
                .enqueue_with_epoch(
                    &relation.id,
                    &relation.owner,
                    &target,
                    1,
                    "boot",
                    1,
                    kaya_core::supervision::Trigger::Waiting,
                    now,
                    now + 60_000,
                )
                .unwrap();
            let job_requeued = state.observation.store.next(now + 2_000).unwrap();
            let prev_events = updated_count.load(Ordering::SeqCst);
            state
                .finish_job_outcome(
                    app.handle(),
                    &auth,
                    job_requeued,
                    ok_report(),
                    &TestJobGate {
                        valid: false,
                        row: None,
                        on_gate: None,
                    },
                )
                .await;
            assert!(state.current.lock().failures.is_empty());
            assert_eq!(updated_count.load(Ordering::SeqCst), prev_events);

            // 1b. !job_valid 且终局不可重排（relation 已失效，abandon 返回 false）→ 记录 failure + emit UPDATED。
            let job_terminal = state.observation.store.next(now + 4_500).unwrap();
            state
                .observation
                .store
                .invalidate_target(&relation.id, &relation.owner, &target)
                .unwrap();
            state
                .finish_job_outcome(
                    app.handle(),
                    &auth,
                    job_terminal,
                    ok_report(),
                    &TestJobGate {
                        valid: false,
                        row: None,
                        on_gate: None,
                    },
                )
                .await;
            assert_eq!(
                state.current.lock().failures.get(&relation.id).copied(),
                Some(STALE)
            );
            assert_eq!(updated_count.load(Ordering::SeqCst), prev_events + 1);
            state.current.lock().failures.clear();
            state
                .observation
                .store
                .reconcile_with_epoch(&relation.id, target.clone(), "boot")
                .unwrap();

            // 2. store.finish 返回 Err（run 已不存在）→ 记录 failure + emit UPDATED。
            state
                .observation
                .store
                .enqueue_with_epoch(
                    &relation.id,
                    &relation.owner,
                    &target,
                    1,
                    "boot",
                    2,
                    kaya_core::supervision::Trigger::Waiting,
                    now,
                    now + 60_000,
                )
                .unwrap();
            let job_finish_err = state.observation.store.next(now + 2_000).unwrap();
            state.observation.store.discard(job_finish_err.clone());
            state
                .finish_job_outcome(
                    app.handle(),
                    &auth,
                    job_finish_err,
                    ok_report(),
                    &TestJobGate {
                        valid: true,
                        row: None,
                        on_gate: None,
                    },
                )
                .await;
            assert_eq!(
                state.current.lock().failures.get(&relation.id).copied(),
                Some(STALE)
            );
            assert_eq!(updated_count.load(Ordering::SeqCst), prev_events + 2);
            state.current.lock().failures.clear();

            // 3. publish_report_claim 返回 None（报告队列满且全部 reserved）→ 记录 supervision_capacity + emit UPDATED。
            let mut hold_reservations = Vec::new();
            for _ in 0..REPORT_LIMIT {
                let token = Arc::new(Uuid::new_v4());
                let mut report =
                    make_received_report(&relation.id, 2, 1, 1, &live_row, now + 60_000);
                report.chat_reservation = Some(Arc::downgrade(&token));
                state.current.lock().reports.push_back(report);
                hold_reservations.push(token);
            }
            state
                .observation
                .store
                .enqueue_with_epoch(
                    &relation.id,
                    &relation.owner,
                    &target,
                    1,
                    "boot",
                    3,
                    kaya_core::supervision::Trigger::Waiting,
                    now,
                    now + 60_000,
                )
                .unwrap();
            let job_cap = state.observation.store.next(now + 2_000).unwrap();
            state
                .finish_job_outcome(
                    app.handle(),
                    &auth,
                    job_cap,
                    ok_report(),
                    &TestJobGate {
                        valid: true,
                        row: Some(live_row.clone()),
                        on_gate: None,
                    },
                )
                .await;
            assert_eq!(
                state.current.lock().failures.get(&relation.id).copied(),
                Some("supervision_capacity")
            );
            assert_eq!(updated_count.load(Ordering::SeqCst), prev_events + 3);
            state.current.lock().failures.clear();
            state.current.lock().reports.clear();
            drop(hold_reservations);

            // 4. claim == None 终局失败（fact 漂移且目标已失效无法重排）→ 记录 failure + emit UPDATED。
            let drifted_row = test_row("writer", 99);
            state
                .observation
                .store
                .enqueue_with_epoch(
                    &relation.id,
                    &relation.owner,
                    &target,
                    1,
                    "boot",
                    4,
                    kaya_core::supervision::Trigger::Waiting,
                    now,
                    now + 60_000,
                )
                .unwrap();
            let job_claim_term = state.observation.store.next(now + 2_000).unwrap();
            let invalidate_on_gate = || {
                let _ = state.observation.store.invalidate_target(
                    &relation.id,
                    &relation.owner,
                    &target,
                );
            };
            state
                .finish_job_outcome(
                    app.handle(),
                    &auth,
                    job_claim_term,
                    ok_report(),
                    &TestJobGate {
                        valid: true,
                        row: Some(drifted_row),
                        on_gate: Some(&invalidate_on_gate),
                    },
                )
                .await;
            assert_eq!(
                state.current.lock().failures.get(&relation.id).copied(),
                Some(STALE)
            );
            assert_eq!(updated_count.load(Ordering::SeqCst), prev_events + 4);

            app.state::<GatewayTauriState>()
                .stop_live_listener_for_test()
                .await;
        })
        .await
        .expect("run_job terminal failure test timed out");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn supervision_request_prunes_stale_reports_and_advances_display_revision() {
        let temp = tempfile::tempdir().unwrap();
        let state = SupervisionState::open(temp.path(), test_host(temp.path())).unwrap();
        state.set_session(Some("session".into()));

        let frame1 = test_frame(1, "writer", 0);
        let row1 = frame1.value.instances[0].clone();
        let rel1 = state
            .observation
            .bind(
                &frame1,
                FollowSelection {
                    pane_id: "pane",
                    agent_id: "codex",
                    pty_session_id: "pty",
                    cli_generation: "7:10",
                    cli_process: TEST_CLI_PROCESS,
                },
                "session",
                "scope",
                "consent",
                1,
            )
            .unwrap();

        let mut frame2 = test_frame(1, "writer-2", 0);
        frame2.value.instances[0].pane_id = "pane-2".into();
        frame2.value.instances[0].generation = Some("8:10".into());
        frame2.value.instances[0].session_id = Some("pty-2".into());
        if let Some(anchor) = frame2.value.instances[0].anchor.as_mut() {
            anchor.pane_id = "pane-2".into();
            anchor.generation = "8:10".into();
            anchor.pty.session_id = "pty-2".into();
            anchor.pty.writer_registration = "writer-2".into();
        }
        let row2 = frame2.value.instances[0].clone();
        let rel2 = state
            .observation
            .bind(
                &frame2,
                FollowSelection {
                    pane_id: "pane-2",
                    agent_id: "codex",
                    pty_session_id: "pty-2",
                    cli_generation: "8:10",
                    cli_process: TEST_CLI_PROCESS,
                },
                "session",
                "scope",
                "consent",
                1,
            )
            .unwrap();

        let now = monotonic_ms();
        {
            let mut current = state.current.lock();
            current
                .reports
                .push_back(make_received_report(&rel1.id, 1, 0, 1, &row1, now + 60_000));
            current
                .reports
                .push_back(make_received_report(&rel2.id, 1, 0, 1, &row2, now + 60_000));
        }

        // 1. 正常 request：仅淘汰 rel1 的报告，保留 rel2，并推进 display_revision。
        let (notice_ok, res_ok) = state.request_update(&rel1.id, now);
        assert!(res_ok.is_ok());
        let notice_ok = notice_ok.expect("request Ok must emit notice");
        assert_eq!(notice_ok.invalidated_report_refs, vec![rel1.id.clone()]);
        assert_eq!(notice_ok.display_revision, "1");
        assert_eq!(state.current.lock().reports.len(), 1);
        assert_eq!(state.current.lock().reports[0].relation_id, rel2.id);

        // 2. QueueFull 时同样使旧报告失格并推进 display_revision。
        for rev in 2..=(1 + kaya_core::supervision::PENDING_LIMIT as u64) {
            let mut f = test_frame(rev, "writer-2", 0);
            f.value.instances[0] = row2.clone();
            f.edges.push(ObservationEdge {
                pane_id: "pane-2".into(),
                agent_id: "codex".into(),
                generation: "8:10".into(),
                writer_registration: "writer-2".into(),
                native: None,
                kind: crate::agent_observation_commands::feed::ObservationEdgeKind::Waiting,
            });
            assert!(state.observation.observe(&f, now).is_empty());
        }
        let (notice_full, res_full) = state.request_update(&rel2.id, now);
        assert_eq!(res_full, Err(STALE.to_string()));
        let notice_full = notice_full.expect("QueueFull must still emit notice");
        assert_eq!(notice_full.invalidated_report_refs, vec![rel2.id.clone()]);
        assert_eq!(notice_full.display_revision, "2");
        assert!(state.current.lock().reports.is_empty());

        // 3. Stale（未知关系）不淘汰报告、不推进 display_revision。
        let (notice_stale, res_stale) = state.request_update("unknown-id", now);
        assert_eq!(res_stale, Err(STALE.to_string()));
        assert!(notice_stale.is_none());
        assert_eq!(state.current.lock().display_revision, 2);
    }

    #[test]
    fn supervision_route_recovers_stopped_gateway_and_preserves_owner_blocked() {
        use kaya_core::gateway::config::{self, GatewayConfig, OwnerClaim};

        let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
        let _home_lock = crate::HOME_LOCK.lock();
        let _home_guard = crate::app_log_tauri::HomeGuard::new();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");
        rt.block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            config::save_config(
                tmp.path(),
                &GatewayConfig {
                    port: 0,
                    ..GatewayConfig::default()
                },
            )
            .unwrap();
            let gw = GatewayTauriState::new(
                tmp.path().to_path_buf(),
                "com.kaya.test.supervision_recover".into(),
            );
            gw.core.set_app_log(false);
            gw.core.set_audit(false);
            gw.core.set_usage(false);
            gw.core.set_privacy(false);
            assert!(gw.live_endpoint().is_none());

            let app = tauri::test::mock_app();
            app.manage(AuthState::new(false));
            app.manage(CodexRuntimeState::with_verified_sidecar_for_test(
                tmp.path().to_path_buf(),
                gw.consumer_bridge(),
            ));
            app.manage(gw);

            // 目录里尚无模型时，先拉起停机网关，再按既有契约报 model_unsupported（而非 gateway_unavailable）。
            let err = resolve_supervision_route(app.handle(), "p_ds", "ds-v4")
                .await
                .expect_err("empty catalog must report model_unsupported after gateway recovery");
            assert_eq!(err, "codex_runtime:model_unsupported");
            let gw_state = app.state::<GatewayTauriState>();
            assert!(
                gw_state.live_endpoint().is_some(),
                "supervision route must recover stopped gateway listener"
            );

            gw_state.stop_live_listener_for_test().await;
            match config::claim_owner(tmp.path(), "com.kaya.other", 19745) {
                OwnerClaim::Acquired => {}
                other => panic!("unexpected owner claim: {other:?}"),
            }
            let blocked = resolve_supervision_route(app.handle(), "p_ds", "ds-v4")
                .await
                .expect_err("foreign owner must fail closed");
            assert_eq!(blocked, "gateway_owner_blocked:com.kaya.other");
            assert!(gw_state.live_endpoint().is_none());
        });
    }
}
