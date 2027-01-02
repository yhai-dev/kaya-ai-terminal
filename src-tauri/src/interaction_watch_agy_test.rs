use super::*;
use crate::app_log_tauri::HomeGuard;

#[test]
fn snapshot_from_registry_keeps_antigravity_wire_state_running_across_agy_turns() {
    let _lock = crate::HOME_LOCK.lock();
    let _home = HomeGuard::new();
    use kaya_core::agents::state_registry::{
        entry_snapshot, new_agent_state_registry, AgentRunState,
    };
    use kaya_core::pty::agy_status::AgyTurnStatus;

    let registry = new_agent_state_registry();
    for seeded_state in [AgentRunState::Waiting, AgentRunState::Idle] {
        kaya_core::agents::state_registry::seed(
            &registry,
            "pane-agy",
            ANTIGRAVITY_CLI_ID,
            seeded_state,
            String::new(),
            Vec::new(),
            None,
        );
        let entries = agent_status_entries_from_registry(&registry);
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].state, "running",
            "AGY wire state must stay 'running' even if registry state is {seeded_state:?}"
        );
    }

    kaya_core::agents::state_registry::seed(
        &registry,
        "pane-agy",
        ANTIGRAVITY_CLI_ID,
        AgentRunState::Running,
        String::new(),
        Vec::new(),
        None,
    );
    for turn in [
        Some(AgyTurnStatus::Waiting),
        Some(AgyTurnStatus::Idle),
        Some(AgyTurnStatus::Done),
        Some(AgyTurnStatus::Working),
        Some(AgyTurnStatus::Error),
    ] {
        sync_agy_registry_status(
            &registry,
            "pane-agy",
            turn,
            None,
            std::time::SystemTime::now(),
        );
        let internal = entry_snapshot(&registry, "pane-agy").unwrap();
        assert_eq!(internal.agy_status, turn);

        let entries = agent_status_entries_from_registry(&registry);
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].state, "running",
            "AGY wire state must stay 'running' for {turn:?}"
        );
    }
}

#[test]
fn watcher_tick_reconciles_agy_before_agent_appeared_snapshot_and_syncs_registry() {
    let _lock = crate::HOME_LOCK.lock();
    let _home = HomeGuard::new();
    use kaya_core::agents::instance::InstanceIdentity;
    use kaya_core::agents::state_registry::{
        entry_snapshot, new_agent_state_registry, RegistrySink,
    };
    use kaya_core::pty::agy_status::{AgyOscFilter, AgyTurnStatus};

    let pty = Arc::new(crate::pty_tauri::PtyState::default());
    let (alive, agy_display) = pty.add_test_pty_slot("pane-agy", "sid-agy-1");
    let owner = InstanceIdentity {
        pid: 120,
        started_at: 901,
    };
    let gen = owner.generation();

    // 模拟 PTY reader 收到 OSC 7501 权限阻塞上报（reconcile 前快照尚未发布）。
    let (_, report) = AgyOscFilter::default().strip(
        b"\x1b]7501;state=blocked:kind=permission:app=antigravity\x07",
        || Some(owner),
    );
    agy_display
        .lock()
        .record(report.expect("valid OSC 7501 report"));
    assert!(pty.agy_status_snapshot().is_empty());

    let state_registry = new_agent_state_registry();
    let captured_on_appeared: Arc<parking_lot::Mutex<Vec<serde_json::Value>>> =
        Arc::new(parking_lot::Mutex::new(Vec::new()));

    struct ImmediateWebviewSnapshotSink {
        registry: kaya_core::agents::state_registry::AgentStateRegistry,
        pty: Arc<crate::pty_tauri::PtyState>,
        captured: Arc<parking_lot::Mutex<Vec<serde_json::Value>>>,
    }
    impl AgentStatusSink for ImmediateWebviewSnapshotSink {
        fn emit(&self, payload: &TuiInteractionPayload) {
            if payload.kind == "agent_appeared" {
                let entries = agent_status_snapshot_entries(&self.registry, &self.pty);
                *self.captured.lock() = entries
                    .into_iter()
                    .map(|e| serde_json::to_value(e).unwrap())
                    .collect();
            }
        }
    }

    let sink_registry = AgentStatusSinkRegistry::new();
    sink_registry.register(
        "agent_state_registry",
        Arc::new(RegistrySink::new(state_registry.clone())),
    );
    sink_registry.register(
        "webview_immediate_snapshot",
        Arc::new(ImmediateWebviewSnapshotSink {
            registry: state_registry.clone(),
            pty: pty.clone(),
            captured: captured_on_appeared.clone(),
        }),
    );

    let agy_confirmed = [("pane-agy", gen.as_str(), &alive)];
    let reconciled =
        pty.reconcile_agy_status_with(agy_confirmed.iter().copied(), |_, _| Some(owner));
    sink_registry.emit(&TuiInteractionPayload {
        kind: "agent_appeared",
        tab_id: "pane-agy".into(),
        agent_id: ANTIGRAVITY_CLI_ID.into(),
        excerpt: String::new(),
        options: Vec::new(),
        status: None,
    });
    let mut emitted_agy = Vec::new();
    publish_reconciled_agy_statuses(
        &state_registry,
        reconciled,
        &agy_confirmed,
        std::time::SystemTime::now(),
        |evt| emitted_agy.push(evt),
    );

    let appeared_rows = captured_on_appeared.lock().clone();
    assert_eq!(appeared_rows.len(), 1);
    assert_eq!(appeared_rows[0]["agent_id"], ANTIGRAVITY_CLI_ID);
    assert_eq!(appeared_rows[0]["state"], "running");
    assert_eq!(
        appeared_rows[0]["agy_status"],
        serde_json::json!({
            "session_id": "sid-agy-1",
            "generation": gen,
            "revision": "1",
            "state": "waiting",
        }),
    );
    assert_eq!(emitted_agy.len(), 1);
    assert_eq!(emitted_agy[0].tab_id(), "pane-agy");
    assert_eq!(emitted_agy[0].state(), Some(AgyTurnStatus::Waiting));

    let reg_entry = entry_snapshot(&state_registry, "pane-agy").unwrap();
    assert_eq!(reg_entry.agy_status, Some(AgyTurnStatus::Waiting));
}
