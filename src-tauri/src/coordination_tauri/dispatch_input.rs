//! 正式派发的空闲闸与本次未提交输入证明；所有正文/画面仅在请求内存。
use kaya_core::agents::catalog::Catalog;
use kaya_core::agents::state_registry::{entry_snapshot, AgentRunState, AgentStateRegistry};
use kaya_core::coordination::model::AgentInstanceKey;
use kaya_core::coordination::outbox::ExecutionGateCheckpoint;
use kaya_core::pty::history::TerminalHistoryStore;
use kaya_core::pty::interaction_watch::{runtime_screen_tail, InteractionWatcher};
use kaya_core::pty::pane_writer::PaneWriteDomain;
use kaya_core::pty::pending_input::{EmptyInputBaseline, PendingInputEcho};
use kaya_core::pty::screen::{ScreenGrid, ScreenSnapshot};
use kaya_core::pty::session::SharedWriter;
use kaya_core::pty::writer_store::TerminalWriterStore;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct InputPhase {
    effect: String,
    claim: String,
    body_hash: Vec<u8>,
    echo: PendingInputEcho,
    empty_baseline: EmptyInputBaseline,
    grid: Arc<parking_lot::Mutex<ScreenGrid>>,
    resize: u64,
    epoch: (u64, u64),
    at: Instant,
}
struct CurrentScreen {
    raw: ScreenSnapshot,
    watcher_text: String,
    resize: u64,
    grid: Arc<parking_lot::Mutex<ScreenGrid>>,
    captured_at: Instant,
}

struct AdmissionFrame {
    fingerprint: String,
    watcher_tail: String,
    grid: Arc<parking_lot::Mutex<ScreenGrid>>,
    resize: u64,
    at: Instant,
    requires_idle: bool,
}

pub(crate) struct DispatchReadiness {
    effect: String,
    claim: String,
    instance: AgentInstanceKey,
    domain: Arc<PaneWriteDomain>,
    writer: SharedWriter,
    writers: TerminalWriterStore,
    history: TerminalHistoryStore,
    registry: AgentStateRegistry,
    watcher: Arc<InteractionWatcher>,
    body: Vec<u8>,
    body_hash: Vec<u8>,
    body_nonempty: bool,
    phase: Option<Arc<InputPhase>>,
    owned_phase: Option<kaya_core::coordination::input_phase::OwnedInputPhaseLease>,
    submitted: bool,
    submitting: Arc<parking_lot::Mutex<Option<Instant>>>,
    body_attempt: Arc<parking_lot::Mutex<Option<Instant>>>,
    prepared: Option<AdmissionFrame>,
    capability_permit: Option<kaya_core::coordination::scheduling::ExecutionCapabilityPermit>,
    continuation_check: Result<Option<kaya_core::pty::writer_store::AutomaticWriteCheck>, String>,
}

pub(crate) fn complete_terminal_checkpoint(
    readiness: &mut DispatchReadiness,
    checkpoint: ExecutionGateCheckpoint,
    prepare: impl FnOnce(&mut DispatchReadiness) -> Result<(), String>,
    authorize: impl FnOnce() -> Result<kaya_core::coordination::work_store::GateReceipt, String>,
    final_flags: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    prepare(readiness)?;
    let receipt = authorize()?;
    final_flags()?;
    if !readiness.writers.verify_observation_binding(
        &readiness.instance.pane_id,
        &readiness.instance.generation,
        &readiness.domain,
        &readiness.instance.agent_id,
    ) {
        return Err(kaya_core::agents::observation::AUTOMATIC_CONTINUATION_PAUSED.into());
    }
    readiness.finalize_authorized_admission(checkpoint, &receipt)
}

impl DispatchReadiness {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        effect: &str,
        claim: &str,
        instance: AgentInstanceKey,
        domain: Arc<PaneWriteDomain>,
        writer: SharedWriter,
        writers: TerminalWriterStore,
        history: TerminalHistoryStore,
        registry: AgentStateRegistry,
        catalog: Arc<Catalog>,
        body: &[u8],
    ) -> Self {
        let (watcher, _) = InteractionWatcher::new(&catalog);
        let continuation_check = writers.automatic_continuation_check(
            &instance.pane_id,
            &instance.generation,
            &domain,
            &instance.agent_id,
        );
        Self {
            continuation_check,
            effect: effect.into(),
            claim: claim.into(),
            instance,
            domain,
            writer,
            writers,
            history,
            registry,
            watcher: Arc::new(watcher),
            body: body.to_vec(),
            body_hash: Sha256::digest(body).to_vec(),
            body_nonempty: !body.is_empty(),
            phase: None,
            owned_phase: None,
            submitted: false,
            submitting: Arc::new(parking_lot::Mutex::new(None)),
            body_attempt: Arc::new(parking_lot::Mutex::new(None)),
            prepared: None,
            capability_permit: None,
        }
    }
    pub(crate) fn set_capability_permit(
        &mut self,
        permit: kaya_core::coordination::scheduling::ExecutionCapabilityPermit,
    ) {
        self.capability_permit = Some(permit);
    }

    pub(crate) fn arm_owned_phase(
        &mut self,
        engine: &kaya_core::coordination::engine::CoordinationEngine,
        runtime: &tokio::runtime::Handle,
        kind: kaya_core::coordination::outbox::ExecutionOutboxKind,
        claim_revision: u64,
    ) -> Result<(), String> {
        let phase = self
            .phase
            .clone()
            .ok_or_else(|| "execution_state_unknown".to_owned())?;
        let instance = self.instance.clone();
        let domain = self.domain.clone();
        let writer = self.writer.clone();
        let writers = self.writers.clone();
        let history = self.history.clone();
        let registry = self.registry.clone();
        let watcher = self.watcher.clone();
        let submitting = self.submitting.clone();
        let body_attempt = self.body_attempt.clone();
        let marker = kaya_core::coordination::input_phase::OwnedInputPhaseLease::new(
            self.effect.clone(),
            self.claim.clone(),
            claim_revision,
            self.instance.clone(),
            kind,
            &self.domain,
            phase.epoch,
            move |_, captured_at, frame_fingerprint| {
                let Some(started) = *body_attempt.lock() else {
                    return false;
                };
                if captured_at < started {
                    return false;
                }
                let Some((current_domain, current_writer, _, _)) =
                    writers.write_domain(&instance.pane_id)
                else {
                    return false;
                };
                if !Arc::ptr_eq(&domain, &current_domain) || !Arc::ptr_eq(&writer, &current_writer)
                {
                    return false;
                }
                let Some(entry) = entry_snapshot(&registry, &instance.pane_id) else {
                    return false;
                };
                if entry.agent_id != instance.agent_id
                    || !entry.safety_observation_continuous()
                    || !entry.observed_instance_checked
                    || entry.observed_instance_generation.as_deref()
                        != Some(instance.generation.as_str())
                    || entry.state == AgentRunState::Exited
                    || phase.at.elapsed() > Duration::from_secs(10)
                {
                    return false;
                }
                let Some(screen) = read_screen(&history, &instance.pane_id) else {
                    return false;
                };
                if screen.resize != phase.resize
                    || !Arc::ptr_eq(&screen.grid, &phase.grid)
                    || screen.raw.observation_fingerprint(screen.resize) != frame_fingerprint
                {
                    return false;
                }
                // 实际 CR 尝试后的帧仍在原写域中；更早的事件不能借当前提交状态豁免。
                if let Some(started) = *submitting.lock() {
                    return captured_at >= started;
                }
                if !matches!(entry.state, AgentRunState::Idle | AgentRunState::Busy) {
                    return false;
                }
                // Task 2:watcher 帧级判定消费帧(由相位快照组装,与
                // related-frame 同一入口);legacy tail 不再是判定输入。
                let frame = kaya_core::pty::screen_frame::ScreenFrame::from_snapshot(
                    &screen.raw,
                    screen.resize,
                    screen.captured_at,
                );
                !watcher.is_waiting(&instance.agent_id, &frame)
                    && !watcher.waiting_region_unknown(&instance.agent_id, &frame)
                    && !watcher.has_busy_indicator(&instance.agent_id, &frame)
                    && !watcher.busy_region_unknown(&instance.agent_id, &frame)
                    && phase.echo.matches(&screen.raw)
            },
        );
        runtime
            .block_on(engine.store().register_owned_input_phase(marker.marker()))
            .map_err(|error| error.code().to_owned())?;
        self.owned_phase = Some(marker);
        Ok(())
    }

    #[cfg(test)]
    fn begin_submit_phase(&self) -> Result<(), String> {
        if !self.submitted || self.owned_phase.is_none() {
            return Err("execution_state_unknown".into());
        }
        *self.submitting.lock() = Some(Instant::now());
        Ok(())
    }

    /// 仅供真实writer在成功撤票后、紧邻OS调用前激活；入队和许可本身不算尝试。
    pub(crate) fn os_admitter(
        &self,
    ) -> impl FnMut(ExecutionGateCheckpoint) -> Result<(), String> + Send + 'static {
        let body = self.body_attempt.clone();
        let submit = self.submitting.clone();
        let body_nonempty = self.body_nonempty;
        let continuation_check = self.continuation_check.clone();
        move |checkpoint| {
            let check = continuation_check.as_ref().map_err(Clone::clone)?;
            if check.as_ref().is_some_and(|check| !check.is_current()) {
                return Err(kaya_core::agents::observation::AUTOMATIC_CONTINUATION_PAUSED.into());
            }
            let denied = || "execution_state_unknown".to_owned();
            match checkpoint {
                ExecutionGateCheckpoint::BodyWrite => {
                    let mut body = body.try_lock().ok_or_else(denied)?;
                    if body.is_some() {
                        return Err(denied());
                    }
                    *body = Some(Instant::now());
                }
                ExecutionGateCheckpoint::SubmitWrite => {
                    let mut body = body.try_lock().ok_or_else(denied)?;
                    let mut submit = submit.try_lock().ok_or_else(denied)?;
                    if submit.is_some() || (body_nonempty && body.is_none()) {
                        return Err(denied());
                    }
                    let at = Instant::now();
                    if !body_nonempty {
                        *body = Some(at);
                    }
                    *submit = Some(at);
                }
                _ => return Err(denied()),
            }
            Ok(())
        }
    }

    pub(crate) fn finalize_authorized_admission(
        &mut self,
        checkpoint: ExecutionGateCheckpoint,
        receipt: &kaya_core::coordination::work_store::GateReceipt,
    ) -> Result<(), String> {
        if !receipt.is_current() {
            return Err("work_write_denied".into());
        }
        self.finalize_admission_with_cwd(checkpoint, Some(receipt))?;
        if !receipt.is_current() {
            return Err("work_write_denied".into());
        }
        Ok(())
    }

    /// 全部native/actor等待之后，只做try快检；随后立即进入原writer上的OS尝试。
    #[cfg(test)]
    fn finalize_admission(&mut self, checkpoint: ExecutionGateCheckpoint) -> Result<(), String> {
        self.finalize_admission_with_cwd(checkpoint, None)
    }

    fn finalize_admission_with_cwd(
        &mut self,
        checkpoint: ExecutionGateCheckpoint,
        receipt: Option<&kaya_core::coordination::work_store::GateReceipt>,
    ) -> Result<(), String> {
        let denied = || "execution_state_unknown".to_owned();
        let check = self.continuation_check.as_ref().map_err(Clone::clone)?;
        if check.as_ref().is_some_and(|check| !check.is_current()) {
            return Err(kaya_core::agents::observation::AUTOMATIC_CONTINUATION_PAUSED.into());
        }
        let prepared = self.prepared.as_ref().ok_or_else(denied)?;
        if prepared.at.elapsed() > Duration::from_secs(10)
            || !self.writers.matches_current_writer(
                &self.instance.pane_id,
                &self.domain,
                &self.writer,
            )
        {
            return Err(denied());
        }
        let history = self.history.try_lock().map_err(|_| denied())?;
        let entry = history
            .get(&self.instance.pane_id)
            .ok_or_else(denied)?
            .clone();
        drop(history);
        let entry = entry.try_lock().map_err(|_| denied())?;
        let grid = entry.live_grid_handle().ok_or_else(denied)?;
        drop(entry);
        if !Arc::ptr_eq(&grid, &prepared.grid) {
            return Err(denied());
        }
        let mut locked = grid.try_lock().ok_or_else(denied)?;
        let resize = locked.resize_generation();
        let raw = locked.input_snapshot();
        if resize != prepared.resize || raw.observation_fingerprint(resize) != prepared.fingerprint
        {
            return Err(denied());
        }
        drop(locked);
        let current = self.registry.try_lock().ok_or_else(denied)?;
        let entry = current.get(&self.instance.pane_id).ok_or_else(denied)?;
        if entry.agent_id != self.instance.agent_id
            || !entry.observed_instance_checked
            || receipt.is_some_and(|receipt| !receipt.matches_cwd(entry))
            || (receipt.is_some()
                && self
                    .capability_permit
                    .as_ref()
                    .is_none_or(|permit| !permit.matches_entry(entry, chrono::Utc::now())))
            || entry.observed_instance_generation.as_deref()
                != Some(self.instance.generation.as_str())
            || !matches!(entry.state, AgentRunState::Idle | AgentRunState::Busy)
            || !entry.try_safety_observation_ready()
            || current
                .values()
                .any(|entry| !entry.try_safety_observation_ready())
        {
            return Err(denied());
        }
        if prepared.requires_idle
            && (entry.state != AgentRunState::Idle
                || !entry.runtime_idle_proof.as_ref().is_some_and(|proof| {
                    proof.is_fresh()
                        && proof.matches(
                            &self.instance.agent_id,
                            &self.instance.generation,
                            &prepared.watcher_tail,
                            resize,
                        )
                }))
        {
            return Err(denied());
        }
        if checkpoint != ExecutionGateCheckpoint::QueueHead {
            let epoch = self.domain.try_dispatch_input_epoch().ok_or_else(denied)?;
            if self
                .phase
                .as_ref()
                .is_some_and(|phase| phase.epoch != epoch)
            {
                return Err(denied());
            }
        }
        if checkpoint == ExecutionGateCheckpoint::BodyWrite {
            if self.owned_phase.is_none() {
                return Err(denied());
            }
        }
        if checkpoint == ExecutionGateCheckpoint::SubmitWrite {
            if !self.submitted
                || self.owned_phase.is_none()
                || (self.body_nonempty
                    && self.body_attempt.try_lock().ok_or_else(denied)?.is_none())
            {
                return Err(denied());
            }
        }
        Ok(())
    }

    fn verify_observation_barrier(&self) -> Result<(), String> {
        let current = self.registry.lock();
        let entry = current
            .get(&self.instance.pane_id)
            .ok_or_else(|| "execution_state_unknown".to_owned())?;
        if entry.agent_id != self.instance.agent_id
            || !entry.observed_instance_checked
            || entry.observed_instance_generation.as_deref()
                != Some(self.instance.generation.as_str())
            || entry.state == AgentRunState::Exited
            || !entry.safety_observation_ready()
            || current.values().any(|entry| {
                entry.has_pending_safety_observations()
                    || (entry.state != AgentRunState::Exited
                        && !entry.safety_observation_continuous())
            })
        {
            return Err("execution_state_unknown".into());
        }
        Ok(())
    }

    pub(crate) fn verify(&mut self, checkpoint: ExecutionGateCheckpoint) -> Result<(), String> {
        if !self.writers.verify_observation_binding(
            &self.instance.pane_id,
            &self.instance.generation,
            &self.domain,
            &self.instance.agent_id,
        ) {
            return Err(kaya_core::agents::observation::AUTOMATIC_CONTINUATION_PAUSED.into());
        }
        self.capability_permit = None;
        let denied = || "execution_state_unknown".to_owned();
        let (current_domain, current_writer, _, _) = self
            .writers
            .write_domain(&self.instance.pane_id)
            .ok_or_else(denied)?;
        if !Arc::ptr_eq(&current_domain, &self.domain)
            || !Arc::ptr_eq(&current_writer, &self.writer)
            || self.effect.is_empty()
            || self.claim.is_empty()
        {
            return Err(denied());
        }
        let entry = entry_snapshot(&self.registry, &self.instance.pane_id).ok_or_else(denied)?;
        if entry.agent_id != self.instance.agent_id
            || !entry.safety_observation_ready()
            || !entry.observed_instance_checked
            || entry.observed_instance_generation.as_deref()
                != Some(self.instance.generation.as_str())
        {
            return Err(denied());
        }
        let screen = read_screen(&self.history, &self.instance.pane_id).ok_or_else(denied)?;
        let tail = runtime_screen_tail(&screen.watcher_text, 15);
        let frame = kaya_core::pty::screen_frame::ScreenFrame::from_snapshot(
            &screen.raw,
            screen.resize,
            screen.captured_at,
        );
        let mut prepared = AdmissionFrame {
            fingerprint: screen.raw.observation_fingerprint(screen.resize),
            watcher_tail: tail.clone(),
            grid: screen.grid.clone(),
            resize: screen.resize,
            at: Instant::now(),
            requires_idle: true,
        };
        // waiting与真正工作指示始终否决，输入回显证明不能覆盖这些事实。
        if self.watcher.is_waiting(&self.instance.agent_id, &frame)
            || self
                .watcher
                .waiting_region_unknown(&self.instance.agent_id, &frame)
            || self
                .watcher
                .has_busy_indicator(&self.instance.agent_id, &frame)
            || self
                .watcher
                .busy_region_unknown(&self.instance.agent_id, &frame)
        {
            return Err(denied());
        }
        let strict_idle = entry.state == AgentRunState::Idle
            && self.watcher.is_idle(&self.instance.agent_id, &frame)
            && entry.runtime_idle_proof.as_ref().is_some_and(|proof| {
                proof.is_fresh()
                    && proof.matches(
                        &self.instance.agent_id,
                        &self.instance.generation,
                        &tail,
                        screen.resize,
                    )
            });
        if checkpoint == ExecutionGateCheckpoint::SubmitWrite {
            let phase = self.phase.as_ref().ok_or_else(denied)?;
            if self.submitted
                || phase.effect != self.effect
                || phase.claim != self.claim
                || phase.body_hash != self.body_hash
                || phase.at.elapsed() > Duration::from_secs(10)
                || self.domain.dispatch_input_epoch() != Some(phase.epoch)
                || screen.resize != phase.resize
                || !Arc::ptr_eq(&phase.grid, &screen.grid)
                || !matches!(entry.state, AgentRunState::Idle | AgentRunState::Busy)
            {
                return Err(denied());
            }
            // 未回显时仍须当前多帧Idle；回显时只容许确定性完整画面差异。
            // 不能因为画面包含正文、旧Idle证明或generic Busy便派发CR。
            let echo = phase.echo.matches(&screen.raw);
            if !(strict_idle && phase.empty_baseline.unchanged(&screen.raw) || echo) {
                return Err(denied());
            }
            self.verify_observation_barrier()?;
            prepared.requires_idle = !echo;
            self.prepared = Some(prepared);
            self.submitted = true;
            return Ok(());
        }
        if !strict_idle {
            return Err(denied());
        }
        if checkpoint != ExecutionGateCheckpoint::QueueHead
            && self.domain.dispatch_input_epoch().is_none()
        {
            return Err(denied());
        }
        if checkpoint == ExecutionGateCheckpoint::BodyWrite {
            let empty_baseline = EmptyInputBaseline::capture(&self.instance.agent_id, &screen.raw)
                .ok_or_else(denied)?;
            self.phase = Some(Arc::new(InputPhase {
                effect: self.effect.clone(),
                claim: self.claim.clone(),
                body_hash: self.body_hash.clone(),
                echo: PendingInputEcho::capture(&self.instance.agent_id, &screen.raw, &self.body),
                empty_baseline,
                grid: screen.grid,
                resize: screen.resize,
                epoch: self.domain.dispatch_input_epoch().ok_or_else(denied)?,
                at: Instant::now(),
            }));
            self.body.clear();
        }
        self.prepared = Some(prepared);
        self.verify_observation_barrier()
    }
}

pub(crate) fn read_owned_phase_screen(
    history: &TerminalHistoryStore,
    pane: &str,
) -> Option<(
    String,
    ScreenSnapshot,
    Arc<parking_lot::Mutex<ScreenGrid>>,
    u64,
)> {
    let screen = read_screen(history, pane)?;
    Some((screen.watcher_text, screen.raw, screen.grid, screen.resize))
}

pub(crate) fn read_owned_phase_captured_screen(
    history: &TerminalHistoryStore,
    pane: &str,
) -> Option<(
    String,
    ScreenSnapshot,
    Arc<parking_lot::Mutex<ScreenGrid>>,
    u64,
    Instant,
)> {
    let screen = read_screen(history, pane)?;
    Some((
        screen.watcher_text,
        screen.raw,
        screen.grid,
        screen.resize,
        screen.captured_at,
    ))
}

// 与watcher同源grid，固定锁序，所有等待都有小上界；未知画面拒绝后续字节。
fn read_screen(history: &TerminalHistoryStore, pane: &str) -> Option<CurrentScreen> {
    let deadline = Instant::now() + Duration::from_millis(50);
    let entry = loop {
        match history.try_lock() {
            Ok(map) => break map.get(pane)?.clone(),
            Err(std::sync::TryLockError::Poisoned(_)) => return None,
            Err(_) if Instant::now() < deadline => std::thread::yield_now(),
            Err(_) => return None,
        }
    };
    let grid = loop {
        match entry.try_lock() {
            Ok(entry) => break entry.live_grid_handle()?,
            Err(std::sync::TryLockError::Poisoned(_)) => return None,
            Err(_) if Instant::now() < deadline => std::thread::yield_now(),
            Err(_) => return None,
        }
    };
    let mut locked = grid.try_lock_until(deadline)?;
    let watcher_text = locked.snapshot().text;
    let raw = locked.input_snapshot();
    let resize = locked.resize_generation();
    let captured_at = Instant::now();
    drop(locked);
    Some(CurrentScreen {
        raw,
        watcher_text,
        resize,
        grid,
        captured_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaya_core::agents::state_registry::{
        new_agent_state_registry, reconcile_observed_instance, seed, AgentRunState,
    };
    use kaya_core::pty::history::{new_terminal_history_store, TerminalHistoryEntry};
    use kaya_core::pty::interaction_watch::{InteractionWatcher, TabObservation};
    use kaya_core::pty::writer_store::{FgDetectFd, WriterEntry};
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    struct Fixture {
        proof: DispatchReadiness,
        domain: Arc<PaneWriteDomain>,
        registry: AgentStateRegistry,
        history: TerminalHistoryStore,
        writers: TerminalWriterStore,
        writer: kaya_core::pty::session::SharedWriter,
        buffer: Arc<parking_lot::Mutex<Vec<u8>>>,
        after_body: Arc<parking_lot::Mutex<Option<(AgentRunState, String)>>>,
    }
    struct EchoWriter {
        buffer: Arc<parking_lot::Mutex<Vec<u8>>>,
        after_body: Arc<parking_lot::Mutex<Option<(AgentRunState, String)>>>,
        registry: AgentStateRegistry,
        history: TerminalHistoryStore,
        record_safety: bool,
    }
    impl std::io::Write for EchoWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.buffer.lock().extend_from_slice(bytes);
            if bytes != b"\r" {
                if let Some((state, screen)) = self.after_body.lock().take() {
                    redraw(&self.history, &screen);
                    if !self.record_safety {
                        // 局部读屏测试不创建未经Engine消费的观察事实；完整链路用显式observer。
                        let mut registry = self.registry.lock();
                        let entry = registry.get_mut("pane").unwrap();
                        entry.state = state;
                        entry.runtime_idle_proof = None;
                        return Ok(bytes.len());
                    }
                    use kaya_core::pty::status_sink::AgentStatusSink;
                    let identity =
                        kaya_core::agents::state_registry::entry_snapshot(&self.registry, "pane")
                            .unwrap();
                    let captured_at = Instant::now();
                    let screen = read_screen(&self.history, "pane").unwrap();
                    kaya_core::agents::state_registry::record_observation_frame(
                        &self.registry,
                        "pane",
                        &identity.agent_id,
                        identity.observed_instance_generation.as_deref(),
                        Some(captured_at),
                        Some(screen.raw.observation_fingerprint(screen.resize)),
                    );
                    kaya_core::agents::state_registry::RegistrySink::new(self.registry.clone())
                        .emit(&kaya_core::pty::status_sink::TuiInteractionPayload {
                            kind: match state {
                                AgentRunState::Busy => "busy",
                                AgentRunState::Waiting => "waiting",
                                AgentRunState::Running => "agent_appeared",
                                AgentRunState::Idle => "idle",
                                AgentRunState::Exited => "agent_exited",
                            },
                            tab_id: "pane".into(),
                            agent_id: identity.agent_id,
                            excerpt: String::new(),
                            options: vec![],
                            status: None,
                        });
                }
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    fn redraw(history: &TerminalHistoryStore, text: &str) {
        let entry = kaya_core::pty::history::get_history_entry(history, "pane").unwrap();
        entry
            .lock()
            .unwrap()
            .feed(format!("\x1b[2J\x1b[H{text}").as_bytes());
    }

    // 与原生循环相同：记录原帧、真实 poll、仅投递真实边沿，再独立采样安全历史。
    fn poll_native_registry(
        watcher: &mut InteractionWatcher,
        registry: &AgentStateRegistry,
        history: &TerminalHistoryStore,
    ) -> Vec<&'static str> {
        use kaya_core::agents::state_registry::{begin_safety_observation_capture, RegistrySink};
        use kaya_core::pty::interaction_watch::InteractionEvent;
        use kaya_core::pty::status_sink::{AgentStatusSink, TuiInteractionPayload};
        let capture = begin_safety_observation_capture(registry, "pane");
        let screen = read_screen(history, "pane").unwrap();
        // 合成帧带真实光标(redraw 的定位字节已在网格里):2026-11-24 起
        // Idle 事件要求输入区为空的光标证据,光标 (0,0) 的帧永远判
        // Unknown,Idle 边沿出不来。
        let obs = TabObservation::from_frame(
            "pane".into(),
            Some("claude-code".into()),
            kaya_core::pty::screen_frame::ScreenFrame::for_test_with_cursor(
                screen.watcher_text,
                screen.resize,
                screen.raw.cursor_row,
                screen.raw.cursor_col,
            ),
            Some("42:100".into()),
            None,
        );
        let sink = RegistrySink::new(registry.clone());
        let mut kinds = Vec::new();
        let events = watcher.poll(std::slice::from_ref(&obs));
        capture.publish(
            &obs,
            Some(screen.captured_at),
            Some(screen.raw.observation_fingerprint(screen.resize)),
            watcher,
        );
        for event in events {
            let (kind, tab_id, agent_id, excerpt, status) = match event {
                InteractionEvent::Waiting {
                    tab_id,
                    agent_id,
                    excerpt,
                } => ("waiting", tab_id, agent_id, excerpt, None),
                InteractionEvent::Idle {
                    tab_id,
                    agent_id,
                    excerpt,
                } => ("idle", tab_id, agent_id, excerpt, None),
                InteractionEvent::Busy {
                    tab_id,
                    agent_id,
                    excerpt,
                } => ("busy", tab_id, agent_id, excerpt, None),
                InteractionEvent::Resolved { tab_id } => {
                    ("resolved", tab_id, String::new(), String::new(), None)
                }
                InteractionEvent::AgentAppeared { tab_id, agent_id } => {
                    ("agent_appeared", tab_id, agent_id, String::new(), None)
                }
                InteractionEvent::AgentExited { tab_id, agent_id } => {
                    ("agent_exited", tab_id, agent_id, String::new(), None)
                }
                InteractionEvent::StatusUpdate {
                    tab_id,
                    agent_id,
                    status,
                } => (
                    "status_update",
                    tab_id,
                    agent_id,
                    String::new(),
                    Some(status),
                ),
            };
            kinds.push(kind);
            sink.emit(&TuiInteractionPayload {
                kind,
                tab_id,
                agent_id,
                excerpt,
                options: vec![],
                status,
            });
        }
        sink.on_polled_observations(std::slice::from_ref(&obs), watcher);
        kaya_core::agents::state_registry::replace_runtime_idle_proofs(
            registry,
            watcher
                .runtime_idle_proof(&obs)
                .map(|proof| ("pane".to_owned(), proof))
                .into_iter()
                .collect(),
        );
        kinds
    }
    fn fixture() -> Fixture {
        fixture_body(b"goal", 20)
    }
    fn fixture_body(body: &[u8], cols: u16) -> Fixture {
        fixture_body_with_observer(body, cols, false)
    }
    fn fixture_body_with_observer(body: &[u8], cols: u16, record_safety: bool) -> Fixture {
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "pane", "claude-code", Some("42:100"));
        let history = new_terminal_history_store();
        let mut entry = TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
        entry.set_size(24, cols);
        entry.feed("result\r\n❯ \r\nfooter\x1b[2;3H".as_bytes());
        history
            .lock()
            .unwrap()
            .insert("pane".into(), Arc::new(std::sync::Mutex::new(entry)));
        let catalog = Arc::new(kaya_core::agents::catalog::load_catalog());
        let (mut watcher, _) = InteractionWatcher::new(&catalog);
        let obs = TabObservation::from_frame(
            "pane".into(),
            Some("claude-code".into()),
            // 光标放在 `❯` 输入行(row 1;与上方真实网格 feed 的
            // `\x1b[2;3H` 一致):2026-11-24 起 Idle 事件/证明要求输入区
            // 为空的光标证据,光标 (0,0) 的帧永远判 Unknown。
            kaya_core::pty::screen_frame::ScreenFrame::for_test_with_cursor(
                "result\n❯ \nfooter",
                0,
                1,
                2,
            ),
            Some("42:100".into()),
            None,
        );
        for _ in 0..10 {
            watcher.poll(std::slice::from_ref(&obs));
        }
        registry.lock().get_mut("pane").unwrap().runtime_idle_proof =
            watcher.runtime_idle_proof(&obs);
        assert!(registry.lock()["pane"].runtime_idle_proof.is_some());
        let domain = PaneWriteDomain::new();
        let buffer = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let after_body = Arc::new(parking_lot::Mutex::new(None));
        let writer: kaya_core::pty::session::SharedWriter =
            Arc::new(parking_lot::Mutex::new(Box::new(EchoWriter {
                buffer: buffer.clone(),
                after_body: after_body.clone(),
                registry: registry.clone(),
                history: history.clone(),
                record_safety,
            })));
        let writers = TerminalWriterStore::new();
        writers.insert(
            "pane".into(),
            WriterEntry {
                domain: domain.clone(),
                writer: writer.clone(),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: FgDetectFd::for_test(),
            },
        );
        let proof = DispatchReadiness::new(
            "effect",
            "claim",
            AgentInstanceKey {
                device_id: "device".into(),
                pane_id: "pane".into(),
                agent_id: "claude-code".into(),
                generation: "42:100".into(),
                native_session_id: None,
            },
            domain.clone(),
            writer.clone(),
            writers.clone(),
            history.clone(),
            registry.clone(),
            catalog,
            body,
        );
        Fixture {
            proof,
            domain,
            registry,
            history,
            writers,
            writer,
            buffer,
            after_body,
        }
    }
    #[tokio::test]
    async fn managed_dispatch_own_echo_survives_production_observed_sync_but_other_busy_is_fenced()
    {
        if crate::test_support::isolated_test(
            "coordination_tauri::dispatch_input::tests::managed_dispatch_own_echo_survives_production_observed_sync_but_other_busy_is_fenced",
        ) {
            return;
        }
        use kaya_core::coordination::{
            engine::{AcceptWorkInput, CoordinationEngine, CoordinationObservation},
            outbox::ExecutionOutboxKind,
            work::{AcceptanceCriterion, ActionScope},
        };
        for (state, screen, restore_echo, late_submit, allowed) in [
            (
                AgentRunState::Busy,
                "result\r\n❯ goal\r\nindependent output",
                true,
                false,
                false,
            ),
            (
                AgentRunState::Busy,
                "result\r\n❯ goal\r\nfooter",
                false,
                true,
                false,
            ),
            (
                AgentRunState::Busy,
                "result\r\n❯ goal\r\nfooter",
                false,
                false,
                true,
            ),
            (
                AgentRunState::Busy,
                "result\r\n❯ goal\r\nindependent output",
                false,
                false,
                false,
            ),
            (
                AgentRunState::Waiting,
                "result\r\n❯ goal\r\nfooter",
                false,
                false,
                false,
            ),
            (
                AgentRunState::Running,
                "result\r\n❯ goal\r\nfooter",
                false,
                false,
                false,
            ),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().join("project");
            std::fs::create_dir(&root).unwrap();
            let (engine, actor) =
                CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device".into())
                    .unwrap();
            engine
                .cutover_begin(0, kaya_core::coordination::cutover::LEGACY_WRITER_GATE_V1)
                .await
                .unwrap();
            engine.cutover_complete(1).await.unwrap();
            let project = engine.ensure_project(&root).await.unwrap();
            engine
                .enroll_project(
                    project.clone(),
                    "claude-code",
                    project.revision,
                    None,
                    false,
                    vec![],
                )
                .await
                .unwrap();
            let mut f = fixture_body_with_observer(b"goal", 20, true);
            kaya_core::agents::state_registry::update_registry_cwd(
                &f.registry,
                "pane",
                root.to_str().unwrap(),
            );
            let target = f.proof.instance.clone();
            let (mandate, work) =
                engine
                    .accept_work(AcceptWorkInput {
                        project_id: project.project_id,
                        goal_summary: "更新接口".into(),
                        acceptance_criteria: vec![
                            AcceptanceCriterion::new("test", "测试通过").unwrap()
                        ],
                        inputs: vec![],
                        declared_write_scope: vec!["src".into()],
                        required_resources: vec![],
                        action_scope: vec![
                            ActionScope::Read,
                            ActionScope::Edit,
                            ActionScope::Dispatch,
                        ],
                        resource_scope: vec![],
                        policy_version: engine
                            .store()
                            .proactivity_policy()
                            .await
                            .unwrap()
                            .policy_version,
                        expected_writer_epoch: 1,
                    })
                    .await
                    .unwrap();
            let dispatch = engine
                .dispatch_work(
                    &work.work_item_id,
                    target.clone(),
                    work.revision,
                    mandate.revision,
                    &f.registry,
                )
                .await
                .unwrap();
            let claim = dispatch.claim.unwrap();
            let effect = engine
                .list_execution_effects(Some(&work.work_item_id))
                .await
                .unwrap()
                .into_iter()
                .find(|e| e.kind == ExecutionOutboxKind::TerminalWrite)
                .unwrap();
            let effect = engine
                .claim_execution_effect(&effect.effect_id)
                .await
                .unwrap();
            f.proof.effect = effect.effect_id.clone();
            f.proof.claim = claim.claim_id.clone();
            *f.after_body.lock() = Some((state, screen.into()));
            let write_engine = engine.clone();
            let handle = tokio::runtime::Handle::current();
            let result = tokio::task::spawn_blocking(move || {
                let admit = f.proof.os_admitter();
                let mut gate = |checkpoint| {
                    if checkpoint == ExecutionGateCheckpoint::SubmitWrite {
                        // 模拟producer在排队时捕获原token/capture；最终同步可先消费并回收槽。
                        let entry =
                            kaya_core::agents::state_registry::entry_snapshot(&f.registry, "pane")
                                .unwrap();
                        let original_busy =
                            entry.cancellation_history.observations().last().cloned();
                        if restore_echo {
                            redraw(&f.history, "result\r\n❯ goal\r\nfooter");
                            use kaya_core::pty::status_sink::AgentStatusSink as _;
                            kaya_core::agents::state_registry::RegistrySink::new(
                                f.registry.clone(),
                            )
                            .emit(
                                &kaya_core::pty::status_sink::TuiInteractionPayload {
                                    kind: "idle",
                                    tab_id: "pane".into(),
                                    agent_id: "claude-code".into(),
                                    excerpt: String::new(),
                                    options: vec![],
                                    status: None,
                                },
                            );
                        }
                        if late_submit {
                            // 原事件早于 CR 尝试，不能借处理时的 submitting 状态豁免。
                            f.proof.verify(ExecutionGateCheckpoint::SubmitWrite)?;
                            f.proof.begin_submit_phase()?;
                        }
                        // 后台 watcher 与正式 Submit 都会走相同的存储观测；不是只测读屏 proof。
                        handle
                            .block_on(write_engine.sync_observed_registry(&f.registry))
                            .map_err(|e| e.code().to_owned())?;
                        let mut observation = CoordinationObservation::new(
                            target.clone(),
                            chrono::Utc::now(),
                            Some(root.clone()),
                        );
                        observation.observed_busy =
                            matches!(entry.state, AgentRunState::Busy | AgentRunState::Waiting)
                                && original_busy.is_some();
                        if let Some(busy) = original_busy {
                            observation.captured_at = busy.captured_at;
                            observation.frame_fingerprint = busy.frame_fingerprint.clone();
                            observation.history_token =
                                Some(entry.cancellation_history.token(busy.sequence));
                            observation.observed_at =
                                chrono::DateTime::<chrono::Utc>::from(busy.observed_at);
                        }
                        handle
                            .block_on(write_engine.observe(observation))
                            .map_err(|e| e.code().to_owned())?;
                    }
                    handle.block_on(super::super::check_terminal_execution_gate(
                        &write_engine,
                        &f.registry,
                        &target,
                        &effect.effect_id,
                        checkpoint,
                        || kaya_core::coordination::outbox::ExecutionGateFacts {
                            coding_enabled: true,
                            tab_grant_valid: true,
                            capabilities_valid: true,
                            target_alive: true,
                            target_generation: Some(target.generation.clone()),
                        },
                    ))?;
                    f.proof.verify(checkpoint)?;
                    if checkpoint == ExecutionGateCheckpoint::BodyWrite {
                        f.proof.arm_owned_phase(
                            &write_engine,
                            &handle,
                            ExecutionOutboxKind::TerminalWrite,
                            claim.revision,
                        )?;
                        f.proof.finalize_admission(checkpoint)?;
                    }
                    if checkpoint == ExecutionGateCheckpoint::SubmitWrite {
                        f.proof.finalize_admission(checkpoint)?;
                    }
                    Ok(())
                };
                let result = super::super::write_terminal_body_and_commit_with_admission(
                    "pane",
                    Some(&claim.claim_id),
                    f.domain.clone(),
                    f.writer.clone(),
                    b"goal".to_vec(),
                    Duration::ZERO,
                    &mut gate,
                    || {
                        handle
                            .block_on(
                                write_engine
                                    .execution()
                                    .mark_running(&claim.claim_id, claim.revision),
                            )
                            .map(|_| ())
                            .map_err(|e| e.code().to_owned())
                    },
                    admit,
                );
                (result, f.buffer.lock().clone())
            })
            .await
            .unwrap();
            assert_eq!(
                result.0.is_ok(),
                allowed,
                "{state:?}: {screen}, {:?}",
                result.0
            );
            assert_eq!(
                result.1,
                if allowed {
                    b"goal\r".to_vec()
                } else {
                    b"goal".to_vec()
                }
            );
            actor.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn managed_dispatch_poll_gap_never_submits_after_independent_frame() {
        if crate::test_support::isolated_test(
            "coordination_tauri::dispatch_input::tests::managed_dispatch_poll_gap_never_submits_after_independent_frame",
        ) {
            return;
        }
        run_managed_dispatch_cases(&[0, 1, 2, 3, 4, 5, 6]).await;
    }

    #[tokio::test]
    async fn managed_dispatch_old_body_sample_before_actual_attempt_is_fenced() {
        if crate::test_support::isolated_test(
            "coordination_tauri::dispatch_input::tests::managed_dispatch_old_body_sample_before_actual_attempt_is_fenced",
        ) {
            return;
        }
        run_managed_dispatch_cases(&[8]).await;
    }

    #[tokio::test]
    async fn managed_dispatch_frame_changes_while_actor_waits_reject_body() {
        if crate::test_support::isolated_test(
            "coordination_tauri::dispatch_input::tests::managed_dispatch_frame_changes_while_actor_waits_reject_body",
        ) {
            return;
        }
        run_managed_dispatch_cases(&[9]).await;
    }

    #[tokio::test]
    async fn managed_dispatch_revoked_after_actor_rejects_actual_body_and_cr() {
        if crate::test_support::isolated_test(
            "coordination_tauri::dispatch_input::tests::managed_dispatch_revoked_after_actor_rejects_actual_body_and_cr",
        ) {
            return;
        }
        run_managed_dispatch_cases(&[10, 11]).await;
    }

    #[tokio::test]
    async fn managed_dispatch_cwd_changes_after_actor_reject_actual_body_and_cr() {
        if crate::test_support::isolated_test(
            "coordination_tauri::dispatch_input::tests::managed_dispatch_cwd_changes_after_actor_reject_actual_body_and_cr",
        ) {
            return;
        }
        run_managed_dispatch_cases(&[14, 15]).await;
    }

    #[tokio::test]
    async fn independent_frame_between_permission_and_os_attempt_is_not_owned_echo() {
        if crate::test_support::isolated_test(
            "coordination_tauri::dispatch_input::tests::independent_frame_between_permission_and_os_attempt_is_not_owned_echo",
        ) {
            return;
        }
        run_managed_dispatch_cases(&[12]).await;
    }

    #[tokio::test]
    async fn managed_dispatch_capability_inputs_change_after_actor_reject_body_and_cr() {
        if crate::test_support::isolated_test(
            "coordination_tauri::dispatch_input::tests::managed_dispatch_capability_inputs_change_after_actor_reject_body_and_cr",
        ) {
            return;
        }
        run_managed_dispatch_cases(&[20, 16, 17, 18, 19]).await;
    }

    #[tokio::test]
    async fn managed_dispatch_authoritative_grant_change_rejects_old_ready_skill_at_body_and_cr() {
        if crate::test_support::isolated_test(
            "coordination_tauri::dispatch_input::tests::managed_dispatch_authoritative_grant_change_rejects_old_ready_skill_at_body_and_cr",
        ) {
            return;
        }
        run_managed_dispatch_cases(&[23, 21, 22]).await;
    }

    #[test]
    fn dispatch_writes_are_isolated_from_parent_waiting_ticket_lock() {
        if crate::test_support::isolated_test(
            "coordination_tauri::dispatch_input::tests::dispatch_writes_are_isolated_from_parent_waiting_ticket_lock",
        ) {
            return;
        }
        // 持锁进程也先隔离，避免本回归自身阻塞同一测试二进制里的其它 writer。
        let _held = kaya_core::remote::peer_agent_access::waiting_tickets()
            .lock()
            .unwrap();
        managed_dispatch_authoritative_grant_change_rejects_old_ready_skill_at_body_and_cr();
        proven_empty_baseline_allows_large_payload_without_an_echo_prediction();
        real_body_echo_can_submit_and_real_body_busy_waiting_or_extra_output_writes_zero_cr();
    }

    async fn run_managed_dispatch_cases(cases: &[u8]) {
        use kaya_core::coordination::{
            engine::{AcceptWorkInput, CoordinationEngine},
            outbox::ExecutionOutboxKind,
            work::{AcceptanceCriterion, ActionScope},
        };
        for &frame_arrival in cases {
            let independent_frame = !matches!(frame_arrival, 0 | 20 | 23);
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().join("project");
            std::fs::create_dir(&root).unwrap();
            let (engine, actor) =
                CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device".into())
                    .unwrap();
            engine.configure_home(directory.path());
            if frame_arrival >= 21 {
                std::fs::create_dir_all(directory.path().join(".claude/skills/review")).unwrap();
                std::fs::write(
                    directory.path().join(".claude/skills/review/SKILL.md"),
                    "---\nname: review\ndescription: review code\nallowed-tools: Read\n---\nReview code.\n",
                ).unwrap();
                kaya_core::memory::store::write_atomic_0600(
                    &directory.path().join(".kaya/model-library.json"),
                    serde_json::to_string(&serde_json::json!({
                        "version": 2, "auto_protocols_migrated": true,
                        "providers": [{"id": "p_12345678", "name": "Fixture", "models": [
                            {"id": "model-test", "enabled": true, "capabilities": ["tool_use"]}
                        ]}]
                    }))
                    .unwrap()
                    .as_bytes(),
                )
                .unwrap();
                engine.replace_model_catalog(
                    crate::agent_model_sync::coordination_model_catalog_snapshot(&engine)
                        .unwrap()
                        .catalog()
                        .clone(),
                );
            }
            engine
                .cutover_begin(0, kaya_core::coordination::cutover::LEGACY_WRITER_GATE_V1)
                .await
                .unwrap();
            engine.cutover_complete(1).await.unwrap();
            let project = engine.ensure_project(&root).await.unwrap();
            let access = engine
                .enroll_project(
                    project.clone(),
                    "claude-code",
                    project.revision,
                    None,
                    frame_arrival >= 21,
                    vec![],
                )
                .await
                .unwrap();
            let second_engine = if frame_arrival >= 21 {
                let (other, actor) = CoordinationEngine::spawn(
                    directory.path().join("work.sqlite"),
                    "device".into(),
                )
                .unwrap();
                Some((other, actor))
            } else {
                None
            };
            let mut f = fixture();
            kaya_core::agents::state_registry::update_registry_cwd(
                &f.registry,
                "pane",
                root.to_str().unwrap(),
            );
            assert!(
                kaya_core::agents::state_registry::record_verified_runtime_status(
                    &f.registry,
                    "pane",
                    "claude-code",
                    Some("42:100".into()),
                    kaya_core::pty::interaction_watch::AgentUiStatus {
                        model: Some("model-test".into()),
                        permission: Some("manual".into()),
                        ..Default::default()
                    },
                )
            );
            let target = f.proof.instance.clone();
            if frame_arrival == 21 {
                // 授权收紧后创建新工作，使用真实当前 Policy；不能让旧 Policy 的
                // 独立拒绝掩盖「新 grant + 旧 Ready snapshot」新签许可的缺口。
                let mut grant = access.grant.clone().unwrap();
                assert!(grant.include_user_config && !grant.user_roots.is_empty());
                let old_revision = grant.revision;
                grant.include_user_config = false;
                grant.user_roots.clear();
                second_engine
                    .as_ref()
                    .unwrap()
                    .0
                    .store()
                    .set_project_access(access.project.revision, Some(old_revision), grant)
                    .await
                    .unwrap();
            }
            let (mandate, work) =
                engine
                    .accept_work(AcceptWorkInput {
                        project_id: project.project_id,
                        goal_summary: "更新接口".into(),
                        acceptance_criteria: vec![
                            AcceptanceCriterion::new("test", "测试通过").unwrap()
                        ],
                        inputs: vec![],
                        declared_write_scope: vec!["src".into()],
                        required_resources: vec![],
                        action_scope: vec![
                            ActionScope::Read,
                            ActionScope::Edit,
                            ActionScope::Dispatch,
                        ],
                        resource_scope: vec![],
                        policy_version: engine
                            .store()
                            .proactivity_policy()
                            .await
                            .unwrap()
                            .policy_version,
                        expected_writer_epoch: 1,
                    })
                    .await
                    .unwrap();
            let mut capability_requirements = engine
                .execution_capability_requirements(&work.work_item_id)
                .await
                .unwrap();
            if frame_arrival >= 21 {
                // 写入桥接层使用真实扫描出的用户 skill，不能只验证空能力集合。
                capability_requirements.required_capabilities = vec!["review".into()];
                assert!(engine.execution_capabilities_current(
                    &capability_requirements,
                    &target,
                    &f.registry,
                    chrono::Utc::now(),
                ));
            }
            let dispatch = engine
                .dispatch_work(
                    &work.work_item_id,
                    target.clone(),
                    work.revision,
                    mandate.revision,
                    &f.registry,
                )
                .await
                .unwrap();
            let claim = dispatch.claim.unwrap();
            let effect = engine
                .list_execution_effects(Some(&work.work_item_id))
                .await
                .unwrap()
                .into_iter()
                .find(|e| e.kind == ExecutionOutboxKind::TerminalWrite)
                .unwrap();
            let effect = engine
                .claim_execution_effect(&effect.effect_id)
                .await
                .unwrap();
            f.proof.effect = effect.effect_id.clone();
            f.proof.claim = claim.claim_id.clone();
            let original_claim_id = claim.claim_id.clone();
            let f_registry = f.registry.clone();
            let write_engine = engine.clone();
            let grant_writer = second_engine.as_ref().map(|(engine, _)| engine.clone());
            let handle = tokio::runtime::Handle::current();
            let result = tokio::task::spawn_blocking(move || {
                let catalog = kaya_core::agents::catalog::load_catalog();
                let (mut watcher, _) = InteractionWatcher::new(&catalog);
                for _ in 0..10 {
                    poll_native_registry(&mut watcher, &f.registry, &f.history);
                }
                let mut foreign_capture = None;
                let mut delayed_body = None;
                let mut actual_admit = f.proof.os_admitter();
                let admit = |checkpoint| {
                    if frame_arrival == 12 && checkpoint == ExecutionGateCheckpoint::BodyWrite {
                        // 模拟最后许可之后的线程调度：正文尚未交给OS，独立原帧已发布。
                        // 当前完整画面恰好等于预测echo，也不能以尚未发生的写入吞掉它。
                        use kaya_core::agents::state_registry::{
                            record_observation_frame, RegistrySink,
                        };
                        use kaya_core::pty::status_sink::{AgentStatusSink, TuiInteractionPayload};
                        redraw(&f.history, "result\r\n❯ goal\r\nfooter");
                        let original = read_screen(&f.history, "pane").unwrap();
                        record_observation_frame(
                            &f.registry,
                            "pane",
                            "claude-code",
                            Some("42:100"),
                            Some(original.captured_at),
                            Some(original.raw.observation_fingerprint(original.resize)),
                        );
                        RegistrySink::new(f.registry.clone()).emit(&TuiInteractionPayload {
                            kind: "busy",
                            tab_id: "pane".into(),
                            agent_id: "claude-code".into(),
                            excerpt: String::new(),
                            options: vec![],
                            status: None,
                        });
                        handle
                            .block_on(write_engine.sync_observed_registry(&f.registry))
                            .map_err(|e| e.code().to_owned())?;
                        redraw(&f.history, "result\r\n❯ \r\nfooter\x1b[2;3H");
                    }
                    actual_admit(checkpoint)
                };
                let mut gate = |checkpoint| {
                    if frame_arrival >= 5 {
                        return complete_terminal_checkpoint(
                            &mut f.proof,
                            checkpoint,
                            |proof| {
                                if checkpoint == ExecutionGateCheckpoint::SubmitWrite {
                                    redraw(&f.history, "result\r\n❯ goal\r\nfooter");
                                    if frame_arrival == 8 {
                                        use kaya_core::agents::state_registry::{
                                            record_observation_frame, RegistrySink,
                                        };
                                        use kaya_core::pty::status_sink::{
                                            AgentStatusSink, TuiInteractionPayload,
                                        };
                                        let (at, fingerprint) = delayed_body
                                            .take()
                                            .expect("original pre-attempt sample");
                                        record_observation_frame(
                                            &f.registry,
                                            "pane",
                                            "claude-code",
                                            Some("42:100"),
                                            Some(at),
                                            Some(fingerprint),
                                        );
                                        RegistrySink::new(f.registry.clone()).emit(
                                            &TuiInteractionPayload {
                                                kind: "busy",
                                                tab_id: "pane".into(),
                                                agent_id: "claude-code".into(),
                                                excerpt: String::new(),
                                                options: vec![],
                                                status: None,
                                            },
                                        );
                                        handle
                                            .block_on(
                                                write_engine.sync_observed_registry(&f.registry),
                                            )
                                            .map_err(|e| e.code().to_owned())?;
                                    }
                                }
                                proof.verify(checkpoint)?;
                                if checkpoint == ExecutionGateCheckpoint::BodyWrite {
                                    proof.arm_owned_phase(
                                        &write_engine,
                                        &handle,
                                        ExecutionOutboxKind::TerminalWrite,
                                        claim.revision,
                                    )?;
                                    if frame_arrival == 8 {
                                        // 原帧在登记phase之后、真正正文尝试之前采到，延迟到写后才投递。
                                        redraw(&f.history, "result\r\n❯ goal\r\nfooter");
                                        let original = read_screen(&f.history, "pane").unwrap();
                                        delayed_body = Some((
                                            original.captured_at,
                                            original.raw.observation_fingerprint(original.resize),
                                        ));
                                        redraw(&f.history, "result\r\n❯ \r\nfooter\x1b[2;3H");
                                    }
                                }
                                if frame_arrival == 22 && checkpoint == ExecutionGateCheckpoint::SubmitWrite
                                {
                                    // 第二 app 的正式 enroll 首事务已完成、扫描尚未开始。
                                    // 仅跨同一个正式存储入口复现该暂停窗口，保留 A 的旧 Ready cache。
                                    let mut grant = access.grant.clone().unwrap();
                                    assert!(grant.include_user_config && !grant.user_roots.is_empty());
                                    let old_revision = grant.revision;
                                    grant.include_user_config = false;
                                    grant.user_roots.clear();
                                    handle.block_on(grant_writer.as_ref().unwrap().store().set_project_access(
                                        access.project.revision, Some(old_revision), grant,
                                    )).unwrap();
                                    assert!(write_engine.execution_capabilities_current(
                                        &capability_requirements, &target, &f.registry, chrono::Utc::now(),
                                    ), "preview 仍旧；实际 prepare 必须重新读取权威 SQL");
                                }
                                let model_catalog = crate::agent_model_sync::coordination_model_catalog_snapshot(&write_engine)?;
                                let permit = handle.block_on(write_engine.execution_capability_permit(
                                    &capability_requirements, &target, &f.registry, chrono::Utc::now(), model_catalog,
                                )).map_err(|error| error.code().to_owned())?;
                                proof.set_capability_permit(permit);
                                if (frame_arrival == 5
                                    && checkpoint == ExecutionGateCheckpoint::SubmitWrite)
                                    || (frame_arrival == 6
                                        && checkpoint == ExecutionGateCheckpoint::BodyWrite)
                                {
                                    use kaya_core::coordination::proactivity::{
                                        PolicyUpdateCommand, ProactivityMode,
                                    };
                                    handle
                                        .block_on(write_engine.store().update_proactivity_policy(
                                            PolicyUpdateCommand {
                                                expected_revision: 0,
                                                mode: ProactivityMode::Off,
                                                stall_after_ms: 60_000,
                                                watchdog_enabled: false,
                                                watchdog_cooldown_ms: 60_000,
                                            },
                                        ))
                                        .map_err(|e| e.code().to_owned())?;
                                }
                                Ok(())
                            },
                            || {
                                let receipt = handle.block_on(
                                    super::super::check_terminal_execution_gate(
                                        &write_engine,
                                        &f.registry,
                                        &target,
                                        &effect.effect_id,
                                        checkpoint,
                                        || kaya_core::coordination::outbox::ExecutionGateFacts {
                                            coding_enabled: true,
                                            tab_grant_valid: true,
                                            capabilities_valid: true,
                                            target_alive: true,
                                            target_generation: Some(target.generation.clone()),
                                        },
                                    ),
                                )?;
                                if frame_arrival == 9
                                    && checkpoint == ExecutionGateCheckpoint::BodyWrite
                                {
                                    // actor已许可，但读屏证书在等待期间被原生新草稿替换，尚无watcher边沿。
                                    redraw(&f.history, "result\r\n❯ unrelated draft\r\nfooter");
                                }
                                if (frame_arrival == 10
                                    && checkpoint == ExecutionGateCheckpoint::BodyWrite)
                                    || (frame_arrival == 11
                                        && checkpoint == ExecutionGateCheckpoint::SubmitWrite)
                                {
                                    use kaya_core::coordination::proactivity::{
                                        PolicyUpdateCommand, ProactivityMode,
                                    };
                                    handle
                                        .block_on(write_engine.store().update_proactivity_policy(
                                            PolicyUpdateCommand {
                                                expected_revision: 0,
                                                mode: ProactivityMode::Off,
                                                stall_after_ms: 60_000,
                                                watchdog_enabled: false,
                                                watchdog_cooldown_ms: 60_000,
                                            },
                                        ))
                                        .unwrap();
                                }
                                if (frame_arrival == 14
                                    && checkpoint == ExecutionGateCheckpoint::BodyWrite)
                                    || (frame_arrival == 15
                                        && checkpoint == ExecutionGateCheckpoint::SubmitWrite)
                                {
                                    kaya_core::agents::state_registry::update_registry_cwd(
                                        &f.registry,
                                        "pane",
                                        "/different-project-after-actor",
                                    );
                                }
                                if (frame_arrival == 16 && checkpoint == ExecutionGateCheckpoint::BodyWrite)
                                    || (frame_arrival == 17 && checkpoint == ExecutionGateCheckpoint::SubmitWrite)
                                {
                                    // 只发布应用内存目录，无SQL/cwd/raw/native变化，数据库票仍有效。
                                    write_engine.replace_model_catalog(Default::default());
                                }
                                if (frame_arrival == 18 && checkpoint == ExecutionGateCheckpoint::BodyWrite)
                                    || (frame_arrival == 19 && checkpoint == ExecutionGateCheckpoint::SubmitWrite)
                                {
                                    assert!(kaya_core::agents::state_registry::record_verified_runtime_status(
                                        &f.registry, "pane", "claude-code", Some("42:100".into()),
                                        kaya_core::pty::interaction_watch::AgentUiStatus {
                                            model: Some("different-model".into()), ..Default::default()
                                        },
                                    ));
                                }
                                Ok(receipt)
                            },
                            || Ok(()),
                        );
                    }
                    if checkpoint == ExecutionGateCheckpoint::SubmitWrite {
                        // 本次正文回显产生唯一 Busy 边沿并已被合法消费。
                        redraw(&f.history, "result\r\n❯ goal\r\nfooter");
                        assert!(poll_native_registry(&mut watcher, &f.registry, &f.history)
                            .contains(&"busy"));
                        handle
                            .block_on(write_engine.sync_observed_registry(&f.registry))
                            .map_err(|e| e.code().to_owned())?;
                        assert!(f.registry.lock()["pane"]
                            .cancellation_history
                            .observations()
                            .is_empty());
                        if frame_arrival == 1 {
                            // 持续 Busy 期间的真实工作帧没有新的 UI 边沿。
                            redraw(&f.history, "result\r\n❯ goal\r\nindependent output");
                            let kinds = poll_native_registry(&mut watcher, &f.registry, &f.history);
                            assert!(!kinds.contains(&"busy") && !kinds.contains(&"waiting"));
                            // 工作帧在最终门禁前消失，当前画面重新满足精确回显证明。
                            redraw(&f.history, "result\r\n❯ goal\r\nfooter");
                            poll_native_registry(&mut watcher, &f.registry, &f.history);
                        }
                    }
                    let gate_result = handle.block_on(super::super::check_terminal_execution_gate(
                        &write_engine,
                        &f.registry,
                        &target,
                        &effect.effect_id,
                        checkpoint,
                        || {
                            if checkpoint == ExecutionGateCheckpoint::SubmitWrite
                                && frame_arrival == 3
                            {
                                // 同步已完成但actor裁决尚未返回：新原帧不能被旧DB快照放行。
                                redraw(&f.history, "result\r\n❯ goal\r\nindependent output");
                                poll_native_registry(&mut watcher, &f.registry, &f.history);
                                redraw(&f.history, "result\r\n❯ goal\r\nfooter");
                                poll_native_registry(&mut watcher, &f.registry, &f.history);
                            }
                            kaya_core::coordination::outbox::ExecutionGateFacts {
                                coding_enabled: true,
                                tab_grant_valid: true,
                                capabilities_valid: true,
                                target_alive: true,
                                target_generation: Some(target.generation.clone()),
                            }
                        },
                    ));
                    if checkpoint == ExecutionGateCheckpoint::SubmitWrite && frame_arrival == 3 {
                        assert!(gate_result.is_err(), "actor门禁必须复验新到的安全观察");
                    }
                    gate_result?;
                    if checkpoint == ExecutionGateCheckpoint::SubmitWrite && frame_arrival == 2 {
                        // 最后actor门禁已经通过后，producer又登记原Busy；当前恢复echo也不能越过本地复核。
                        redraw(&f.history, "result\r\n❯ goal\r\nindependent output");
                        poll_native_registry(&mut watcher, &f.registry, &f.history);
                        redraw(&f.history, "result\r\n❯ goal\r\nfooter");
                        poll_native_registry(&mut watcher, &f.registry, &f.history);
                    }
                    if checkpoint == ExecutionGateCheckpoint::SubmitWrite && frame_arrival == 4 {
                        seed(
                            &f.registry,
                            "other-pane",
                            "claude-code",
                            AgentRunState::Idle,
                            String::new(),
                            vec![],
                            None,
                        );
                        reconcile_observed_instance(
                            &f.registry,
                            "other-pane",
                            "claude-code",
                            Some("43:100"),
                        );
                        foreign_capture = Some(
                            kaya_core::agents::state_registry::begin_safety_observation_capture(
                                &f.registry,
                                "other-pane",
                            ),
                        );
                    }
                    f.proof.verify(checkpoint)?;
                    if checkpoint == ExecutionGateCheckpoint::BodyWrite {
                        f.proof.arm_owned_phase(
                            &write_engine,
                            &handle,
                            ExecutionOutboxKind::TerminalWrite,
                            claim.revision,
                        )?;
                        f.proof.finalize_admission(checkpoint)?;
                    }
                    if checkpoint == ExecutionGateCheckpoint::SubmitWrite {
                        f.proof.finalize_admission(checkpoint)?;
                    }
                    Ok(())
                };
                let result = super::super::write_terminal_body_and_commit_with_admission(
                    "pane",
                    Some(&claim.claim_id),
                    f.domain.clone(),
                    f.writer.clone(),
                    b"goal".to_vec(),
                    Duration::ZERO,
                    &mut gate,
                    || {
                        handle
                            .block_on(
                                write_engine
                                    .execution()
                                    .mark_running(&claim.claim_id, claim.revision),
                            )
                            .map(|_| ())
                            .map_err(|e| e.code().to_owned())
                    },
                    admit,
                );
                drop(gate);
                drop(foreign_capture);
                (result, f.buffer.lock().clone())
            })
            .await
            .unwrap();
            assert_eq!(
                result.1,
                if matches!(frame_arrival, 6 | 9 | 10 | 14 | 16 | 18 | 21) {
                    vec![]
                } else if independent_frame {
                    b"goal".to_vec()
                } else {
                    b"goal\r".to_vec()
                },
                "case={frame_arrival}, result={:?}",
                result.0
            );
            assert_eq!(
                result.0.is_ok(),
                !independent_frame,
                "sampled independent frame={independent_frame}: {:?}",
                result.0
            );
            if independent_frame {
                let _ = engine.sync_observed_registry(&f_registry).await;
                use kaya_core::coordination::execution::{ClaimExecutionState, ClaimOccupancy};
                let held = engine.execution().held_claims().await.unwrap();
                let original = held
                    .iter()
                    .find(|claim| claim.claim_id == original_claim_id)
                    .unwrap();
                if frame_arrival < 4 || frame_arrival == 12 {
                    assert_eq!(original.execution_state, ClaimExecutionState::Unknown);
                }
                assert_eq!(original.occupancy, ClaimOccupancy::Held);
            }
            if let Some((_, second_actor)) = second_engine {
                second_actor.shutdown().await.unwrap();
            }
            actor.shutdown().await.unwrap();
        }
    }

    #[test]
    fn stable_opencode_drafts_are_rejected_before_body_and_cr() {
        if crate::test_support::isolated_test(
            "coordination_tauri::dispatch_input::tests::stable_opencode_drafts_are_rejected_before_body_and_cr",
        ) {
            return;
        }
        for (draft,cursor) in [
            ("result\r\n┃ do not send this draft\r\n┃ Build · Model · low\r\n╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\r\nctrl+p commands","\x1b[2;26H"),
            ("result\r\n┃ do not send this draft\r\n┃ \r\n┃ Build · Model · low\r\n╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\r\nctrl+p commands","\x1b[3;3H"),
        ] {
            let mut f=fixture_body(b"goal",80);
            redraw(&f.history,&format!("{draft}{cursor}"));
            {let mut registry=f.registry.lock();registry.get_mut("pane").unwrap().agent_id="opencode".into();}
            reconcile_observed_instance(&f.registry,"pane","opencode",Some("42:100"));
            let catalog=kaya_core::agents::catalog::load_catalog();
            let (mut watcher,_)=InteractionWatcher::new(&catalog);
            let screen=read_screen(&f.history,"pane").unwrap();
            // 合成帧带真实光标(redraw 已按屏幕形态定位):2026-11-24 起
            // Idle 事件/证明要求输入区为空的同一帧证据。
            let observation=TabObservation::from_frame("pane".into(),Some("opencode".into()),kaya_core::pty::screen_frame::ScreenFrame::for_test_with_cursor(screen.watcher_text,screen.resize,screen.raw.cursor_row,screen.raw.cursor_col),Some("42:100".into()),None);
            for _ in 0..10 {watcher.poll(std::slice::from_ref(&observation));}
            // 2026-11-24 review 修复:稳定草稿帧**不再签发**空闲证明 —
            // 输入区证明为空是 Idle 事件的前置,草稿帧连证明都拿不到
            // (旧行为是「证明在、写闸靠 EmptyInputBaseline 拦」,新行为
            // 在更上游就不发 Idle/证明,写安全只强不弱)。
            assert!(watcher.runtime_idle_proof(&observation).is_none(),
                "stable opencode draft must not get an idle proof");
            {let mut registry=f.registry.lock();let entry=registry.get_mut("pane").unwrap();entry.state=AgentRunState::Idle;entry.runtime_idle_proof=None;}
            f.proof.instance.agent_id="opencode".into();
            f.proof.watcher=Arc::new(watcher);
            let result=super::super::write_terminal_body("pane",None,f.domain.clone(),f.writer.clone(),b"goal".to_vec(),Duration::ZERO,|checkpoint|f.proof.verify(checkpoint));
            assert!(result.is_err(),"a native Idle draft must not receive managed input");
            assert!(!result.unwrap_err().after_write);
            assert!(f.buffer.lock().is_empty());
        }
    }

    #[test]
    fn proven_empty_baseline_allows_large_payload_without_an_echo_prediction() {
        if crate::test_support::isolated_test(
            "coordination_tauri::dispatch_input::tests::proven_empty_baseline_allows_large_payload_without_an_echo_prediction",
        ) {
            return;
        }
        let body = "a large task with multiple lines\n".repeat(100);
        let mut f = fixture_body(body.as_bytes(), 20);
        let result = super::super::write_terminal_body(
            "pane",
            None,
            f.domain.clone(),
            f.writer.clone(),
            body.as_bytes().to_vec(),
            Duration::ZERO,
            |checkpoint| f.proof.verify(checkpoint),
        );
        assert!(result.is_ok());
        let mut expected = body.into_bytes();
        expected.push(b'\r');
        assert_eq!(*f.buffer.lock(), expected);
    }

    #[test]
    fn every_prebody_checkpoint_requires_current_multiframe_idle() {
        for checkpoint in [
            ExecutionGateCheckpoint::QueueHead,
            ExecutionGateCheckpoint::PaneBound,
            ExecutionGateCheckpoint::BodyWrite,
        ] {
            for state in [
                AgentRunState::Busy,
                AgentRunState::Waiting,
                AgentRunState::Running,
            ] {
                let mut f = fixture();
                f.registry.lock().get_mut("pane").unwrap().state = state;
                assert!(
                    f.proof.verify(checkpoint).is_err(),
                    "{checkpoint:?} {state:?}"
                );
            }
            let mut f = fixture();
            f.registry
                .lock()
                .get_mut("pane")
                .unwrap()
                .runtime_idle_proof = None;
            assert!(f.proof.verify(checkpoint).is_err());
        }
    }
    #[test]
    fn own_exact_echo_allows_cr_but_other_busy_waiting_or_output_does_not() {
        for (state, screen, allowed) in [
            (AgentRunState::Busy, "result\r\n❯ goal\r\nfooter", true),
            (
                AgentRunState::Busy,
                "result\r\n❯ goal\r\nextra output",
                false,
            ),
            (AgentRunState::Waiting, "result\r\n❯ goal\r\nfooter", false),
            (AgentRunState::Running, "result\r\n❯ goal\r\nfooter", false),
            (
                AgentRunState::Busy,
                "result\r\n❯ goal\r\nDo you want to proceed?",
                false,
            ),
        ] {
            let mut f = fixture();
            let _guard = f
                .domain
                .acquire_until(std::time::Instant::now() + Duration::from_secs(1))
                .unwrap();
            f.proof.verify(ExecutionGateCheckpoint::BodyWrite).unwrap();
            redraw(&f.history, screen);
            f.registry.lock().get_mut("pane").unwrap().state = state;
            f.registry
                .lock()
                .get_mut("pane")
                .unwrap()
                .runtime_idle_proof = None;
            assert_eq!(
                f.proof.verify(ExecutionGateCheckpoint::SubmitWrite).is_ok(),
                allowed,
                "{state:?}: {screen}"
            );
        }
    }
    #[test]
    fn real_body_echo_can_submit_and_real_body_busy_waiting_or_extra_output_writes_zero_cr() {
        if crate::test_support::isolated_test(
            "coordination_tauri::dispatch_input::tests::real_body_echo_can_submit_and_real_body_busy_waiting_or_extra_output_writes_zero_cr",
        ) {
            return;
        }
        for (body, cols, state, screen, allowed) in [
            (
                "goal",
                20,
                AgentRunState::Busy,
                "result\r\n❯ goal\r\nfooter",
                true,
            ),
            (
                "1234567890abcdefghij",
                12,
                AgentRunState::Busy,
                "result\r\n❯ 1234567890\r\n  abcdefghij\r\nfooter",
                true,
            ),
            (
                "中文任务中文任务",
                12,
                AgentRunState::Busy,
                "result\r\n❯ 中文任务中\r\n  文任务\r\nfooter",
                true,
            ),
            (
                "goal",
                20,
                AgentRunState::Busy,
                "result\r\n❯ goal\r\nnew output",
                false,
            ),
            (
                "goal",
                20,
                AgentRunState::Waiting,
                "result\r\n❯ goal\r\nfooter",
                false,
            ),
            (
                "goal",
                20,
                AgentRunState::Running,
                "result\r\n❯ goal\r\nfooter",
                false,
            ),
        ] {
            let mut f = fixture_body(body.as_bytes(), cols);
            *f.after_body.lock() = Some((state, screen.into()));
            f.proof.verify(ExecutionGateCheckpoint::QueueHead).unwrap();
            let result = super::super::write_terminal_body(
                "pane",
                None,
                f.domain.clone(),
                f.writer.clone(),
                body.as_bytes().to_vec(),
                Duration::ZERO,
                |checkpoint| f.proof.verify(checkpoint),
            );
            assert_eq!(result.is_ok(), allowed, "{body}: {screen}");
            let expected = if allowed {
                format!("{body}\r")
            } else {
                body.into()
            };
            assert_eq!(*f.buffer.lock(), expected.as_bytes());
            if !allowed {
                assert!(result.unwrap_err().after_write);
            }
        }
    }
    #[test]
    fn actual_submit_rejects_instance_domain_epoch_and_inflight_generation_changes() {
        if crate::test_support::isolated_test(
            "coordination_tauri::dispatch_input::tests::actual_submit_rejects_instance_domain_epoch_and_inflight_generation_changes",
        ) {
            return;
        }
        for change in 0..4 {
            let mut f = fixture();
            *f.after_body.lock() = Some((AgentRunState::Busy, "result\r\n❯ goal\r\nfooter".into()));
            let result = super::super::write_terminal_body(
                "pane",
                None,
                f.domain.clone(),
                f.writer.clone(),
                b"goal".to_vec(),
                Duration::ZERO,
                |checkpoint| {
                    if checkpoint == ExecutionGateCheckpoint::SubmitWrite {
                        match change {
                            0 => {
                                reconcile_observed_instance(
                                    &f.registry,
                                    "pane",
                                    "claude-code",
                                    Some("43:101"),
                                );
                            }
                            1 => f.writers.insert(
                                "pane".into(),
                                WriterEntry {
                                    domain: PaneWriteDomain::new(),
                                    writer: f.writer.clone(),
                                    alive: Arc::new(AtomicBool::new(true)),
                                    fg_fd: FgDetectFd::for_test(),
                                },
                            ),
                            2 => f.domain.quarantine_user_input(),
                            _ => {
                                // helper正持原writer锁，因此此任务只会超时推进代际，绝不会先写入。
                                assert!(f
                                    .domain
                                    .write_bounded(&f.writer, b"stale", Duration::from_millis(1))
                                    .is_err());
                            }
                        }
                    }
                    f.proof.verify(checkpoint)
                },
            );
            assert!(result.unwrap_err().after_write);
            assert_eq!(f.buffer.lock().as_slice(), b"goal");
            if change == 3 {
                // 部分正文失败后原域保持隔离；不得靠重新取域放行排队 Enter。
                assert!(f
                    .domain
                    .acquire_until(Instant::now() + Duration::from_secs(1))
                    .is_err());
                assert_eq!(f.buffer.lock().as_slice(), b"goal");
            }
        }
    }
    #[test]
    fn busy_pattern_vetoes_even_exact_pending_input_echo() {
        let mut f = fixture_body(b"WORKING", 20);
        let mut catalog = kaya_core::agents::catalog::load_catalog();
        catalog
            .agents
            .iter_mut()
            .find(|entry| entry.id == "claude-code")
            .unwrap()
            .busy_patterns
            .push("WORKING".into());
        f.proof.watcher = Arc::new(InteractionWatcher::new(&catalog).0);
        let _guard = f
            .domain
            .acquire_until(Instant::now() + Duration::from_secs(1))
            .unwrap();
        f.proof.verify(ExecutionGateCheckpoint::BodyWrite).unwrap();
        redraw(&f.history, "result\r\n❯ WORKING\r\nfooter");
        f.registry.lock().get_mut("pane").unwrap().state = AgentRunState::Busy;
        assert!(f
            .proof
            .verify(ExecutionGateCheckpoint::SubmitWrite)
            .is_err());
    }
    #[test]
    fn pending_input_certificate_is_one_use_and_has_an_absolute_deadline() {
        let mut f = fixture();
        let _guard = f
            .domain
            .acquire_until(Instant::now() + Duration::from_secs(1))
            .unwrap();
        f.proof.verify(ExecutionGateCheckpoint::BodyWrite).unwrap();
        redraw(&f.history, "result\r\n❯ goal\r\nfooter");
        Arc::get_mut(f.proof.phase.as_mut().unwrap()).unwrap().at =
            Instant::now() - Duration::from_secs(11);
        assert!(f
            .proof
            .verify(ExecutionGateCheckpoint::SubmitWrite)
            .is_err());
        Arc::get_mut(f.proof.phase.as_mut().unwrap()).unwrap().at = Instant::now();
        f.proof
            .verify(ExecutionGateCheckpoint::SubmitWrite)
            .unwrap();
        assert!(f
            .proof
            .verify(ExecutionGateCheckpoint::SubmitWrite)
            .is_err());
    }
    #[test]
    fn submit_rejects_native_identity_domain_replacement_and_input_epoch_changes() {
        for change in 0..3 {
            let mut f = fixture();
            let _guard = f
                .domain
                .acquire_until(std::time::Instant::now() + Duration::from_secs(1))
                .unwrap();
            f.proof.verify(ExecutionGateCheckpoint::BodyWrite).unwrap();
            redraw(&f.history, "result\r\n❯ goal\r\nfooter");
            match change {
                0 => {
                    reconcile_observed_instance(&f.registry, "pane", "claude-code", Some("43:101"));
                }
                1 => {
                    f.writers.insert(
                        "pane".into(),
                        WriterEntry {
                            domain: PaneWriteDomain::new(),
                            writer: f.writer.clone(),
                            alive: Arc::new(AtomicBool::new(true)),
                            fg_fd: FgDetectFd::for_test(),
                        },
                    );
                }
                _ => f.domain.quarantine_user_input(),
            }
            assert!(f
                .proof
                .verify(ExecutionGateCheckpoint::SubmitWrite)
                .is_err());
        }
    }
    #[test]
    fn native_interrupt_after_body_denies_cr_without_releasing_input_quarantine() {
        if crate::test_support::isolated_test(
            "coordination_tauri::dispatch_input::tests::native_interrupt_after_body_denies_cr_without_releasing_input_quarantine",
        ) {
            return;
        }
        use kaya_core::agents::observation::{
            AutomaticContinuationFence, FenceReason, InitialScopeState, ScopeIdentity,
        };
        let f = fixture();
        let dir = tempfile::tempdir().unwrap();
        let fence = Arc::new(AutomaticContinuationFence::load(
            dir.path().join("scopes.json"),
            "epoch",
        ));
        let scope = fence
            .register(
                ScopeIdentity::new(
                    "device",
                    "boot",
                    "install",
                    42,
                    100,
                    "pane",
                    "42:100",
                    f.domain.registration_id(),
                    "pty",
                )
                .unwrap(),
                InitialScopeState::Open,
            )
            .unwrap();
        f.writers.set_automatic_continuation_fence(fence.clone());
        let proof = DispatchReadiness::new(
            "effect",
            "claim",
            f.proof.instance.clone(),
            f.domain.clone(),
            f.writer.clone(),
            f.writers.clone(),
            f.history.clone(),
            f.registry.clone(),
            Arc::new(kaya_core::agents::catalog::load_catalog()),
            b"goal",
        );
        let admitted = proof.os_admitter();
        let outcome = super::super::write_terminal_body_and_commit_with_admission(
            "pane",
            None,
            f.domain.clone(),
            f.writer.clone(),
            b"goal".to_vec(),
            Duration::ZERO,
            |checkpoint| {
                if checkpoint == ExecutionGateCheckpoint::SubmitWrite {
                    fence
                        .pause(&scope.scope_id, FenceReason::NativeInterrupt)
                        .unwrap();
                }
                Ok(())
            },
            || Ok(()),
            admitted,
        );
        assert!(outcome.is_err());
        assert_eq!(&*f.buffer.lock(), b"goal");
        assert!(proof.body_attempt.lock().is_some());
        assert!(proof.submitting.lock().is_none());
        assert!(
            f.domain.acquire_until(Instant::now()).is_err(),
            "正文可能已写后继续保留输入隔离"
        );
    }

    #[test]
    fn new_observation_registration_revokes_already_prepared_unscoped_dispatch() {
        use kaya_core::agents::observation::{
            AutomaticContinuationFence, InitialScopeState, ScopeIdentity,
        };
        let f = fixture();
        let dir = tempfile::tempdir().unwrap();
        let fence = Arc::new(AutomaticContinuationFence::load(
            dir.path().join("scopes.json"),
            "epoch",
        ));
        f.writers.set_automatic_continuation_fence(fence.clone());
        let proof = DispatchReadiness::new(
            "effect",
            "claim",
            f.proof.instance.clone(),
            f.domain.clone(),
            f.writer.clone(),
            f.writers.clone(),
            f.history.clone(),
            f.registry.clone(),
            Arc::new(kaya_core::agents::catalog::load_catalog()),
            b"goal",
        );
        let mut admitted = proof.os_admitter();
        fence
            .register(
                ScopeIdentity::new(
                    "device",
                    "boot",
                    "install",
                    42,
                    100,
                    "pane",
                    "42:100",
                    f.domain.registration_id(),
                    "pty",
                )
                .unwrap(),
                InitialScopeState::Open,
            )
            .unwrap();
        assert!(admitted(ExecutionGateCheckpoint::BodyWrite).is_err());
        assert!(proof.body_attempt.lock().is_none());
        assert!(f.buffer.lock().is_empty());
    }

    #[test]
    fn region_unknown_conservatively_rejects_bare_frames_but_allows_idle_prose_and_closed_dialog() {
        if crate::test_support::isolated_test(
            "coordination_tauri::dispatch_input::tests::region_unknown_conservatively_rejects_bare_frames_but_allows_idle_prose_and_closed_dialog",
        ) {
            return;
        }
        let prepare_idle_fixture = |agent_id: &str, idle_screen: &str| -> Fixture {
            let mut f = fixture_body(b"goal", 40);
            if agent_id != "claude-code" {
                f.registry.lock().remove("pane");
                seed(
                    &f.registry,
                    "pane",
                    agent_id,
                    AgentRunState::Idle,
                    String::new(),
                    vec![],
                    None,
                );
                reconcile_observed_instance(&f.registry, "pane", agent_id, Some("42:100"));
                f.proof.instance.agent_id = agent_id.into();
            }
            redraw(&f.history, idle_screen);
            let screen = read_screen(&f.history, "pane").unwrap();
            let catalog = kaya_core::agents::catalog::load_catalog();
            let (mut watcher, _) = InteractionWatcher::new(&catalog);
            let obs = TabObservation::from_frame(
                "pane".into(),
                Some(agent_id.into()),
                kaya_core::pty::screen_frame::ScreenFrame::for_test_with_cursor(
                    screen.watcher_text,
                    screen.resize,
                    screen.raw.cursor_row,
                    screen.raw.cursor_col,
                ),
                Some("42:100".into()),
                None,
            );
            for _ in 0..10 {
                watcher.poll(std::slice::from_ref(&obs));
            }
            f.registry
                .lock()
                .get_mut("pane")
                .unwrap()
                .runtime_idle_proof = watcher.runtime_idle_proof(&obs);
            assert!(
                f.registry.lock()["pane"].runtime_idle_proof.is_some(),
                "idle fixture must produce runtime_idle_proof for {agent_id}"
            );
            f.proof.watcher = Arc::new(watcher);
            f
        };

        // 1) 裸未归属 waiting_region_unknown 与 busy_region_unknown 在 SubmitWrite 被保守拦截。
        let kimi_idle =
            " ╭──────────╮\r\n │ >        │\r\n ╰──────────╯\r\n K3 thinking: high\x1b[2;6H";
        for unattributed_screen in [
            "Run this command?",
            "Run this command?\r\n  $ echo [goal ● active 12s]\r\n1. Approve once\r\n2. Reject",
        ] {
            let mut f = prepare_idle_fixture("kimi-code", kimi_idle);
            let _guard = f
                .domain
                .acquire_until(Instant::now() + Duration::from_secs(1))
                .unwrap();
            f.proof.verify(ExecutionGateCheckpoint::BodyWrite).unwrap();
            redraw(&f.history, unattributed_screen);
            f.registry.lock().get_mut("pane").unwrap().state = AgentRunState::Busy;
            assert!(
                f.proof
                    .verify(ExecutionGateCheckpoint::SubmitWrite)
                    .is_err(),
                "裸未归属帧必须保守拒绝: {unattributed_screen:?}"
            );
        }

        // 2) 健康空闲屏上的 prose 与已关闭历史对话框（含旧 busy 痕迹）：
        //    - claude-code prose 与 kimi-code 已关闭历史对话框（含 [1 task running]）
        //      在 QueueHead / PaneBound / BodyWrite 均不得误拒；
        //    - opencode（输入底边 ╹▀ 在正文回显期间仍在屏）走完整 write_terminal_body
        //      直至 SubmitWrite 提交 `goal\r` 均不得误拒。
        for (agent_id, screen_text) in [
            (
                "claude-code",
                "Assistant prose: Do you want to proceed?\r\n❯ \r\nfooter\x1b[2;3H",
            ),
            (
                "kimi-code",
                "…\r\n  ▶ Run this command?\r\n\r\n   $ echo [1 task running]\r\n\r\n   ▶ 1. Approve once\r\n     2. Reject\r\n\r\n ╭──────────╮\r\n │ >        │\r\n ╰──────────╯\r\n K3 thinking: high\x1b[10;6H",
            ),
        ] {
            for checkpoint in [
                ExecutionGateCheckpoint::QueueHead,
                ExecutionGateCheckpoint::PaneBound,
                ExecutionGateCheckpoint::BodyWrite,
            ] {
                let mut f = prepare_idle_fixture(agent_id, screen_text);
                let _guard = f
                    .domain
                    .acquire_until(Instant::now() + Duration::from_secs(1))
                    .unwrap();
                let res = f.proof.verify(checkpoint);
                assert!(
                    res.is_ok(),
                    "健康空闲屏不得被误拦 ({agent_id} {checkpoint:?}): {res:?}"
                );
            }
        }

        for (before, after, label) in [
            (
                "Assistant prose: △ Permission required\r\n┃ \r\n┃ Build · Model · low\r\n╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\r\nctrl+p commands\x1b[2;3H",
                "Assistant prose: △ Permission required\r\n┃ goal\r\n┃ Build · Model · low\r\n╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\r\nctrl+p commands",
                "opencode prose",
            ),
            (
                "△ Permission required\r\n# Shell command\r\n$ ls\r\nAllow once   Allow always   Reject\r\n┃ \r\n┃ Build · Model · low\r\n╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\r\nctrl+p commands\x1b[5;3H",
                "△ Permission required\r\n# Shell command\r\n$ ls\r\nAllow once   Allow always   Reject\r\n┃ goal\r\n┃ Build · Model · low\r\n╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\r\nctrl+p commands",
                "opencode closed dialog",
            ),
        ] {
            let mut f = prepare_idle_fixture("opencode", before);
            *f.after_body.lock() = Some((AgentRunState::Busy, after.into()));
            let res = super::super::write_terminal_body(
                "pane",
                None,
                f.domain.clone(),
                f.writer.clone(),
                b"goal".to_vec(),
                Duration::ZERO,
                |checkpoint| f.proof.verify(checkpoint),
            );
            assert!(res.is_ok(), "{label} 不得被误拦: {res:?}");
            assert_eq!(*f.buffer.lock(), b"goal\r");
        }
    }
}
