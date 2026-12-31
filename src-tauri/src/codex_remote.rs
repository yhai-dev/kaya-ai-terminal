//! 每次确认只在内存中保留一张待决票。离开回合、取消或超时均删除，不能通过历史恢复重放。
use kaya_core::chat_runtime::codex_host::CodexRuntimeHost;
use kaya_core::chat_runtime::codex_remote::{RemoteApproval, RemoteRequest};
use kaya_core::llm::turn_lifecycle::{TurnIdentity, TurnLifecycleRegistry};
use parking_lot::Mutex;
use std::{collections::HashMap, sync::Arc};
use tauri::{Emitter, Manager};
use tokio::sync::oneshot;

#[derive(Default)]
pub(crate) struct Pending(Mutex<HashMap<String, (TurnIdentity, oneshot::Sender<bool>)>>);
impl Pending {
    fn decide(
        &self,
        id: &str,
        identity: &TurnIdentity,
        allow: bool,
        registry: &TurnLifecycleRegistry,
    ) -> bool {
        let mut pending = self.0.lock();
        if !pending.get(id).is_some_and(|(owner, _)| owner == identity) {
            return false;
        }
        let Some((_, tx)) = pending.remove(id) else {
            return false;
        };
        let valid = registry.is_live_holder(identity);
        tx.send(allow && valid).is_ok() && valid
    }
}

pub(crate) struct Broker {
    app: tauri::AppHandle,
    registry: Arc<TurnLifecycleRegistry>,
    pending: Pending,
}

struct Waiting<'a>(&'a Broker, String);
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.pending.0.lock().remove(&self.1);
        let _ = self.0.app.emit_to("main", "codex-git-closed", &self.1);
    }
}

#[async_trait::async_trait]
impl RemoteApproval for Broker {
    fn current(&self, identity: &TurnIdentity) -> bool {
        self.registry.is_live_holder(identity)
    }
    async fn confirm(&self, request: &RemoteRequest) -> bool {
        if !self.current(&request.identity) {
            return false;
        }
        let ticket = Waiting(self, uuid::Uuid::new_v4().to_string());
        let (tx, rx) = oneshot::channel();
        self.pending
            .0
            .lock()
            .insert(ticket.1.clone(), (request.identity.clone(), tx));
        if self
            .app
            .emit_to(
                "main",
                "codex-git-request",
                serde_json::json!({"id":ticket.1,"request":request}),
            )
            .is_err()
        {
            return false;
        }
        rx.await.unwrap_or(false) && self.current(&request.identity)
    }
}
pub(crate) fn install(
    app: &tauri::AppHandle,
    host: &CodexRuntimeHost,
    registry: Arc<TurnLifecycleRegistry>,
) {
    let broker = Arc::new(Broker {
        app: app.clone(),
        registry,
        pending: Pending::default(),
    });
    host.set_remote_approval(broker.clone());
    app.manage(broker);
}

#[tauri::command]
pub(crate) fn codex_git_decide(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Arc<Broker>>,
    id: String,
    identity: TurnIdentity,
    allow: bool,
) -> bool {
    window.label() == "main" && state.pending.decide(&id, &identity, allow, &state.registry)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decision_checks_owner_and_can_only_be_used_once() {
        let registry = Arc::new(TurnLifecycleRegistry::default());
        let pending = Pending::default();
        let lease = registry.register(
            "c".into(),
            Some("turn".into()),
            "desktop".into(),
            None,
            Some("session".into()),
            Some("owner".into()),
        );
        lease.activate();
        let identity = lease.identity();
        let (tx, mut rx) = oneshot::channel();
        pending
            .0
            .lock()
            .insert("ticket".into(), (identity.clone(), tx));
        let mut other = identity.clone();
        other.owner_view_id = Some("another".into());
        assert!(!pending.decide("ticket", &other, true, &registry));
        assert!(pending.decide("ticket", &identity, true, &registry));
        assert!(rx.try_recv().unwrap());
        assert!(!pending.decide("ticket", &identity, true, &registry));
        let (tx, mut rx) = oneshot::channel();
        pending
            .0
            .lock()
            .insert("next".into(), (identity.clone(), tx));
        registry.detach(&identity.process_epoch, &identity.runtime_turn_id, "owner");
        assert!(!pending.decide("next", &identity, true, &registry));
        assert!(!rx.try_recv().unwrap());
    }
}
