//! 原生 Codex 5 类交互审批/提问桌面代理（单次终结、服务端窗口身份绑定、权限子集核验）。
//! 仅内存中保留一次性待决票（绝不落盘）；窗口关闭、回合中止、持权变更或超时均自动以合法 `cancel_response()` 终结。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use kaya_core::chat_runtime::codex_host::CodexRuntimeHost;
use kaya_core::chat_runtime::codex_interaction::{
    ApprovalDecision, ElicitationAction, NativeInteractionBroker, NativeInteractionKind,
    NativeInteractionRequest, NativeInteractionResponse,
};
use kaya_core::llm::turn_lifecycle::{TurnIdentity, TurnLifecycleRegistry};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{json, Value};
use tauri::{Emitter, Manager};
use tokio::sync::oneshot;

pub const NATIVE_INTERACTION_REQUEST_EVENT: &str = "codex-native-interaction-request";
pub const NATIVE_INTERACTION_CLOSED_EVENT: &str = "codex-native-interaction-closed";
const MAX_PENDING_INTERACTIONS: usize = 64;
const DEFAULT_INTERACTION_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const HOLDER_POLL_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Deserialize)]
pub struct NativeRespondArgs {
    pub ticket_id: String,
    pub identity: TurnIdentity,
    pub response: NativeInteractionResponse,
}

fn validate_response(kind: &NativeInteractionKind, response: &NativeInteractionResponse) -> bool {
    use NativeInteractionKind as K;
    use NativeInteractionResponse as R;
    match (kind, response) {
        (
            K::CommandExecutionApproval {
                available_decisions,
                ..
            },
            R::CommandExecution { decision },
        ) => *decision == ApprovalDecision::Cancel || available_decisions.contains(decision),
        (K::FileChangeApproval { .. }, R::FileChange { .. }) => true,
        (
            K::PermissionsApproval {
                permissions: req, ..
            },
            R::Permissions { permissions, .. },
        ) => permissions_within_requested(permissions, req),
        (K::UserInput { questions, .. }, R::UserInput { answers }) => {
            answers.keys().all(|k| questions.iter().any(|q| q.id == *k))
        }
        (K::McpElicitation { .. }, R::McpElicitation { action, content }) => {
            *action == ElicitationAction::Accept || content.is_none()
        }
        _ => false,
    }
}

fn is_deny_entry(e: &Value) -> bool {
    e.get("access").and_then(Value::as_str) == Some("deny")
}

/// 要求 `ga` 是 `ra` 的有序子序列；若批准了任何文件访问，必须按原序完整保留 `ra` 中每条 `deny` 规则。
fn entries_preserve_requested_denies(ga: &[Value], ra: &[Value], grants_fs: bool) -> bool {
    let mut gi = 0usize;
    for r in ra {
        if ga.get(gi) == Some(r) {
            gi += 1;
        } else if grants_fs && is_deny_entry(r) {
            return false;
        }
    }
    gi == ga.len()
}

/// 严格校验批准权限子集不超过原 `PermissionsApproval` 请求（空 `{}` 恒视为拒绝，绝不削弱原 `deny` 规则）。
fn permissions_within_requested(granted: &Value, requested: &Value) -> bool {
    let Some(gm) = granted.as_object() else {
        return false;
    };
    if gm.is_empty() {
        return true;
    }
    let Some(rm) = requested.as_object() else {
        return false;
    };
    gm.iter().all(|(k, gv)| match (k.as_str(), gv) {
        ("network" | "fileSystem", Value::Null) => true,
        ("network", Value::Object(gn)) => gn.iter().all(|(nk, nv)| match (nk.as_str(), nv) {
            ("enabled", Value::Null | Value::Bool(false)) => true,
            ("enabled", Value::Bool(true)) => {
                rm.get("network")
                    .and_then(|n| n.get("enabled"))
                    .and_then(Value::as_bool)
                    == Some(true)
            }
            _ => false,
        }),
        ("fileSystem", Value::Object(gfs)) => {
            let rfs = rm.get("fileSystem").and_then(Value::as_object);
            let rfs_arr = |k: &str| rfs.and_then(|r| r.get(k)).and_then(Value::as_array);
            let (req_entries, g_entries) = (
                rfs_arr("entries"),
                gfs.get("entries").and_then(Value::as_array),
            );
            let grants_fs = ["read", "write"].iter().any(|f| {
                gfs.get(*f)
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty())
            }) || g_entries.is_some_and(|ga| ga.iter().any(|e| !is_deny_entry(e)));
            if grants_fs
                && req_entries.is_some_and(|ra| {
                    ra.iter().any(is_deny_entry)
                        && !g_entries
                            .is_some_and(|ga| entries_preserve_requested_denies(ga, ra, true))
                })
            {
                return false;
            }
            gfs.iter().all(|(fk, fv)| match fk.as_str() {
                "read" | "write" => {
                    fv.is_null()
                        || fv.as_array().is_some_and(|ga| {
                            ga.iter().all(Value::is_string)
                                && (ga.is_empty()
                                    || rfs_arr(fk)
                                        .is_some_and(|ra| ga.iter().all(|i| ra.contains(i))))
                        })
                }
                "entries" => {
                    fv.is_null()
                        || fv.as_array().is_some_and(|ga| {
                            ga.is_empty()
                                || req_entries.is_some_and(|ra| {
                                    entries_preserve_requested_denies(ga, ra, grants_fs)
                                })
                        })
                }
                "globScanMaxDepth" => {
                    fv.is_null()
                        || fv.as_u64().is_some_and(|d| {
                            d >= 1
                                && rfs
                                    .and_then(|r| r.get("globScanMaxDepth"))
                                    .and_then(Value::as_u64)
                                    .is_some_and(|rd| d <= rd)
                        })
                }
                _ => false,
            })
        }
        _ => false,
    })
}

struct Ticket {
    window_label: String,
    identity: TurnIdentity,
    kind: NativeInteractionKind,
    cancel_response: NativeInteractionResponse,
    deadline: tokio::time::Instant,
    tx: oneshot::Sender<NativeInteractionResponse>,
}

#[derive(Default)]
struct Pending(Mutex<HashMap<String, Ticket>>);

pub(crate) struct Broker<R: tauri::Runtime = tauri::Wry> {
    app: tauri::AppHandle<R>,
    registry: Arc<TurnLifecycleRegistry>,
    pending: Arc<Pending>,
    timeout: Duration,
}

impl<R: tauri::Runtime> Broker<R> {
    pub(crate) fn with_timeout(
        app: tauri::AppHandle<R>,
        registry: Arc<TurnLifecycleRegistry>,
        timeout: Duration,
    ) -> Self {
        Self {
            app,
            registry,
            pending: Arc::new(Pending::default()),
            timeout,
        }
    }

    pub(crate) fn respond(&self, caller_window_label: &str, args: NativeRespondArgs) -> bool {
        let mut map = self.pending.0.lock();
        let Some(ticket) = map.get(&args.ticket_id) else {
            return false;
        };
        if ticket.window_label != caller_window_label || ticket.identity != args.identity {
            return false;
        }
        if tokio::time::Instant::now() >= ticket.deadline
            || !self.registry.is_live_holder(&ticket.identity)
        {
            if let Some(dead) = map.remove(&args.ticket_id) {
                let _ = dead.tx.send(dead.cancel_response);
            }
            return false;
        }
        if !validate_response(&ticket.kind, &args.response) {
            return false;
        }
        map.remove(&args.ticket_id)
            .is_some_and(|t| t.tx.send(args.response).is_ok())
    }

    pub(crate) fn cancel_window(&self, window_label: &str) {
        let drained: Vec<(String, Ticket)> = {
            let mut map = self.pending.0.lock();
            let ids: Vec<String> = map
                .iter()
                .filter_map(|(id, t)| (t.window_label == window_label).then(|| id.clone()))
                .collect();
            ids.into_iter()
                .filter_map(|id| map.remove(&id).map(|t| (id, t)))
                .collect()
        };
        for (ticket_id, ticket) in drained {
            let _ = ticket.tx.send(ticket.cancel_response);
            let _ = self
                .app
                .emit_to(window_label, NATIVE_INTERACTION_CLOSED_EVENT, &ticket_id);
        }
    }
}

struct Waiting<R: tauri::Runtime>(tauri::AppHandle<R>, Arc<Pending>, String, String);

impl<R: tauri::Runtime> Drop for Waiting<R> {
    fn drop(&mut self) {
        self.1 .0.lock().remove(&self.2);
        let _ = self
            .0
            .emit_to(&self.3, NATIVE_INTERACTION_CLOSED_EVENT, &self.2);
    }
}

impl<R: tauri::Runtime + 'static> NativeInteractionBroker for Broker<R> {
    fn request(
        &self,
        conversation_id: String,
        window_label: Option<String>,
        turn_identity: Option<TurnIdentity>,
        request: NativeInteractionRequest,
    ) -> BoxFuture<'static, NativeInteractionResponse> {
        let cancel = request.cancel_response();
        let (Some(window_label), Some(identity)) =
            (window_label.filter(|w| w == "main"), turn_identity)
        else {
            return Box::pin(async move { cancel });
        };
        if !self.registry.is_live_holder(&identity) {
            return Box::pin(async move { cancel });
        }
        let ticket_id = uuid::Uuid::new_v4().to_string();
        let deadline = tokio::time::Instant::now() + self.timeout;
        let payload = json!({
            "ticket_id": ticket_id, "conversation_id": conversation_id,
            "identity": identity, "kind": request.kind_name(), "payload": &request.kind,
        });
        let (tx, mut rx) = oneshot::channel();
        {
            let mut map = self.pending.0.lock();
            if map.len() >= MAX_PENDING_INTERACTIONS {
                return Box::pin(async move { cancel });
            }
            map.insert(
                ticket_id.clone(),
                Ticket {
                    window_label: window_label.clone(),
                    identity: identity.clone(),
                    kind: request.kind,
                    cancel_response: cancel.clone(),
                    deadline,
                    tx,
                },
            );
        }
        let waiting = Waiting(
            self.app.clone(),
            Arc::clone(&self.pending),
            ticket_id,
            window_label.clone(),
        );
        let (app, registry) = (self.app.clone(), Arc::clone(&self.registry));
        Box::pin(async move {
            let _waiting = waiting;
            if app
                .emit_to(&window_label, NATIVE_INTERACTION_REQUEST_EVENT, payload)
                .is_err()
            {
                return cancel;
            }
            let sleep = tokio::time::sleep_until(deadline);
            tokio::pin!(sleep);
            let mut poll = tokio::time::interval(HOLDER_POLL_INTERVAL);
            poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    res = &mut rx => return match res {
                        Ok(resp) if registry.is_live_holder(&identity) => resp,
                        _ => cancel,
                    },
                    _ = &mut sleep => return cancel,
                    _ = poll.tick() => if !registry.is_live_holder(&identity) { return cancel; }
                }
            }
        })
    }
}

pub(crate) fn install<R: tauri::Runtime + 'static>(
    app: &tauri::AppHandle<R>,
    host: &CodexRuntimeHost,
    registry: Arc<TurnLifecycleRegistry>,
) {
    let broker = Arc::new(Broker::with_timeout(
        app.clone(),
        registry,
        DEFAULT_INTERACTION_TIMEOUT,
    ));
    host.set_native_interaction_broker(broker.clone());
    app.manage(broker);
}

#[tauri::command]
pub(crate) fn codex_native_respond<R: tauri::Runtime>(
    window: tauri::WebviewWindow<R>,
    state: tauri::State<'_, Arc<Broker<R>>>,
    args: NativeRespondArgs,
) -> bool {
    state.respond(window.label(), args)
}

#[cfg(test)]
#[path = "codex_interaction_test.rs"]
mod tests;
