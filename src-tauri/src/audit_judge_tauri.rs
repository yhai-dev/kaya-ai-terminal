//! 审计 judge 取消句柄。两阶段 reserve/fetch 防止 cancel 早于请求注册而漏取消。
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Weak};

use futures::future::{AbortHandle, AbortRegistration, Abortable};
use kaya_core::net::audit_judge::{JudgeRequest, JudgeResponse, JUDGE_TIMEOUT};
use parking_lot::Mutex;
use tokio::time::Instant;

const MAX_REQUESTS: usize = 16;

struct Reservation {
    abort: AbortHandle,
    registration: Option<AbortRegistration>,
    created: Instant,
}

type Requests = Mutex<HashMap<String, Reservation>>;

#[derive(Default)]
pub struct JudgeRequests(Arc<Requests>);

fn cancel(requests: &Requests, id: &str) {
    if let Some(entry) = requests.lock().remove(id) {
        entry.abort.abort();
    }
}

struct Cleanup<'a> {
    requests: &'a Requests,
    id: &'a str,
}

impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        cancel(self.requests, self.id);
    }
}

impl JudgeRequests {
    fn reserve(&self) -> Result<String, String> {
        let mut requests = self.0.lock();
        if requests.len() >= MAX_REQUESTS {
            return Err("audit_judge_busy".into());
        }
        let id = uuid::Uuid::new_v4().to_string();
        let (abort, registration) = AbortHandle::new_pair();
        let created = Instant::now();
        requests.insert(
            id.clone(),
            Reservation {
                abort,
                registration: Some(registration),
                created,
            },
        );
        drop(requests);
        // 即使前端在 reserve 后消失，也会在总 deadline 释放记录和在途 socket。
        let weak: Weak<Requests> = Arc::downgrade(&self.0);
        let expired_id = id.clone();
        tokio::spawn(async move {
            tokio::time::sleep_until(created + JUDGE_TIMEOUT).await;
            if let Some(requests) = weak.upgrade() {
                cancel(&requests, &expired_id);
            }
        });
        Ok(id)
    }

    async fn run<T>(
        &self,
        id: &str,
        future: impl Future<Output = Result<T, String>>,
    ) -> Result<T, String> {
        self.run_with_timeout(id, future, JUDGE_TIMEOUT).await
    }

    async fn run_with_timeout<T>(
        &self,
        id: &str,
        future: impl Future<Output = Result<T, String>>,
        timeout: std::time::Duration,
    ) -> Result<T, String> {
        let (registration, remaining) = {
            let mut requests = self.0.lock();
            let entry = requests.get_mut(id).ok_or("audit_judge_cancelled")?;
            let registration = entry
                .registration
                .take()
                .ok_or("audit_judge_invalid_request")?;
            (
                registration,
                timeout.saturating_sub(entry.created.elapsed()),
            )
        };
        let _cleanup = Cleanup {
            requests: &self.0,
            id,
        };
        if remaining.is_zero() {
            return Err("audit_judge_timeout".into());
        }
        match tokio::time::timeout(remaining, Abortable::new(future, registration)).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("audit_judge_cancelled".into()),
            Err(_) => Err("audit_judge_timeout".into()),
        }
    }
}

#[tauri::command]
pub async fn audit_judge_reserve(state: tauri::State<'_, JudgeRequests>) -> Result<String, String> {
    state.reserve()
}

#[tauri::command]
pub async fn audit_judge_fetch(
    state: tauri::State<'_, JudgeRequests>,
    request_id: String,
    args: JudgeRequest,
) -> Result<JudgeResponse, String> {
    state
        .run(&request_id, kaya_core::net::audit_judge::fetch(args))
        .await
}

#[tauri::command]
pub async fn audit_judge_cancel(
    state: tauri::State<'_, JudgeRequests>,
    request_id: String,
) -> Result<(), String> {
    cancel(&state.inner().0, &request_id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[tokio::test]
    async fn cancellation_before_fetch_never_polls_the_outbound_future() {
        let state = JudgeRequests::default();
        let id = state.reserve().unwrap();
        cancel(&state.0, &id);
        let polled = AtomicBool::new(false);
        let result = state
            .run(&id, async {
                polled.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await;
        assert_eq!(result.unwrap_err(), "audit_judge_cancelled");
        assert!(!polled.load(Ordering::SeqCst));
        assert!(state.0.lock().is_empty());
    }

    #[tokio::test]
    async fn expired_reservation_never_polls_outbound_before_timeout() {
        let state = JudgeRequests::default();
        let id = state.reserve().unwrap();
        let polled = AtomicBool::new(false);
        let result = state
            .run_with_timeout(
                &id,
                async {
                    polled.store(true, Ordering::SeqCst);
                    Ok(())
                },
                std::time::Duration::ZERO,
            )
            .await;
        assert_eq!(result.unwrap_err(), "audit_judge_timeout");
        assert!(!polled.load(Ordering::SeqCst));
        assert!(state.0.lock().is_empty());
    }

    #[tokio::test]
    async fn cancellation_in_flight_drops_future_and_late_cancel_never_revives_it() {
        let state = JudgeRequests::default();
        let id = state.reserve().unwrap();
        let dropped = AtomicBool::new(false);
        struct Dropped<'a>(&'a AtomicBool);
        impl Drop for Dropped<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let request = state.run(&id, async {
            let _drop = Dropped(&dropped);
            futures::future::pending::<Result<(), String>>().await
        });
        tokio::pin!(request);
        tokio::select! {
            result = &mut request => panic!("should wait: {result:?}"),
            _ = tokio::task::yield_now() => {}
        }
        cancel(&state.0, &id);
        assert_eq!(request.await.unwrap_err(), "audit_judge_cancelled");
        assert!(dropped.load(Ordering::SeqCst));
        cancel(&state.0, &id);
        assert!(state.0.lock().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_and_success_release_records_and_reservations_are_bounded() {
        let state = JudgeRequests::default();
        let id = state.reserve().unwrap();
        assert_eq!(state.run(&id, async { Ok(42) }).await.unwrap(), 42);
        assert!(state.0.lock().is_empty());
        cancel(&state.0, &id);
        for _ in 0..MAX_REQUESTS {
            state.reserve().unwrap();
        }
        assert_eq!(state.reserve().unwrap_err(), "audit_judge_busy");
        tokio::task::yield_now().await;
        tokio::time::advance(JUDGE_TIMEOUT).await;
        tokio::task::yield_now().await;
        assert!(state.0.lock().is_empty());
        let id = state.reserve().unwrap();
        assert!(state
            .run(&id, futures::future::pending::<Result<(), String>>())
            .await
            .is_err());
        assert!(state.0.lock().is_empty());
    }
    #[test]
    fn actual_ipc_accepts_shared_snake_case_dto_and_cancel_consumes_the_id() {
        fn request(cmd: &str, body: serde_json::Value) -> tauri::webview::InvokeRequest {
            tauri::webview::InvokeRequest {
                cmd: cmd.into(),
                callback: tauri::ipc::CallbackFn(0),
                error: tauri::ipc::CallbackFn(1),
                url: if cfg!(windows) {
                    "http://tauri.localhost"
                } else {
                    "tauri://localhost"
                }
                .parse()
                .unwrap(),
                body: tauri::ipc::InvokeBody::Json(body),
                headers: Default::default(),
                invoke_key: tauri::test::INVOKE_KEY.into(),
            }
        }
        let app = tauri::test::mock_builder()
            .manage(JudgeRequests::default())
            .invoke_handler(tauri::generate_handler![
                audit_judge_reserve,
                audit_judge_fetch,
                audit_judge_cancel
            ])
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();
        let id = tauri::test::get_ipc_response(
            &webview,
            request("audit_judge_reserve", serde_json::json!({})),
        )
        .unwrap()
        .deserialize::<String>()
        .unwrap();
        tauri::test::get_ipc_response(
            &webview,
            request("audit_judge_cancel", serde_json::json!({ "requestId": id })),
        )
        .unwrap();
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/audit-judge-wire.json"))
                .unwrap();
        // 到达 cancelled 业务错误，证明顶层 requestId 与内层 api_key 都解码成功。
        let result = tauri::test::get_ipc_response(
            &webview,
            request(
                "audit_judge_fetch",
                serde_json::json!({ "requestId": id, "args": fixture["request"] }),
            ),
        );
        assert_eq!(
            result.err().unwrap(),
            serde_json::json!("audit_judge_cancelled")
        );
        let mut wrong = fixture["request"].clone();
        wrong["apiKey"] = wrong.as_object_mut().unwrap().remove("api_key").unwrap();
        let result = tauri::test::get_ipc_response(
            &webview,
            request(
                "audit_judge_fetch",
                serde_json::json!({ "requestId": id, "args": wrong }),
            ),
        );
        assert_ne!(
            result.err().unwrap(),
            serde_json::json!("audit_judge_cancelled")
        );
    }
}
