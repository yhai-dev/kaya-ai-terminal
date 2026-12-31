#![allow(dead_code)]
//! L5b3 契约底座：托管 PTY 异步合并 FlowCredit 队列。
//! 按不可变 `(scope_id, host_id, host_session_id)` 归因，严禁在热 IPC 或锁内发 RPC。

use kaya_pty_protocol::{HostId, HostSessionId};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle, ThreadId},
};

pub(crate) const DEFAULT_MAX_PENDING_KEYS: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FlowCreditKey {
    pub scope_id: u64,
    pub host_id: HostId,
    pub host_session_id: HostSessionId,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PendingCredit {
    frames: u64,
    bytes: u64,
}

type DispatchFn = Arc<dyn Fn(&FlowCreditKey, u32, u64) + Send + Sync + 'static>;

#[derive(Default)]
struct QueueState {
    stopped: bool,
    worker_running: bool,
    worker_tid: Option<ThreadId>,
    worker: Option<JoinHandle<()>>,
    order: VecDeque<FlowCreditKey>,
    pending: HashMap<FlowCreditKey, PendingCredit>,
    #[cfg(test)]
    shutdown_waiters: usize,
}

struct QueueShared {
    state: Mutex<QueueState>,
    cv: Condvar,
}

impl QueueShared {
    fn lock(&self) -> std::sync::MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

struct RunningGuard<'a>(&'a QueueShared);
impl Drop for RunningGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.0.lock();
        st.worker_running = false;
        st.worker_tid = None;
        self.0.cv.notify_all();
    }
}

pub(crate) struct FlowCreditQueue {
    max_pending_keys: usize,
    dispatch: DispatchFn,
    shared: Arc<QueueShared>,
}

impl FlowCreditQueue {
    pub(crate) fn new(
        max_pending_keys: usize,
        dispatch: impl Fn(&FlowCreditKey, u32, u64) + Send + Sync + 'static,
    ) -> Self {
        Self {
            max_pending_keys,
            dispatch: Arc::new(dispatch),
            shared: Arc::new(QueueShared {
                state: Mutex::new(QueueState::default()),
                cv: Condvar::new(),
            }),
        }
    }

    /// 合并入队。已停止、新键超上限或线程拉起失败返回 `false`；
    /// 未停止时的 `(0, 0)` 为 no-op 返回 `true`（不拉起后台线程）。
    pub(crate) fn enqueue(&self, key: FlowCreditKey, frames: u32, bytes: u64) -> bool {
        let mut st = self.shared.lock();
        if st.stopped {
            return false;
        }
        if frames == 0 && bytes == 0 {
            return true;
        }
        let is_existing = st.pending.contains_key(&key);
        if !is_existing && st.pending.len() >= self.max_pending_keys {
            return false;
        }
        if st.worker.is_none() {
            let shared = Arc::clone(&self.shared);
            let dispatch = Arc::clone(&self.dispatch);
            let Ok(handle) = thread::Builder::new()
                .name("pty-host-credit".into())
                .spawn(move || worker_loop(shared, dispatch))
            else {
                return false;
            };
            st.worker_tid = Some(handle.thread().id());
            st.worker_running = true;
            st.worker = Some(handle);
        }
        if let Some(entry) = st.pending.get_mut(&key) {
            entry.frames = entry.frames.saturating_add(u64::from(frames));
            entry.bytes = entry.bytes.saturating_add(bytes);
        } else {
            st.pending.insert(
                key.clone(),
                PendingCredit {
                    frames: u64::from(frames),
                    bytes,
                },
            );
            st.order.push_back(key);
        }
        self.shared.cv.notify_one();
        true
    }

    pub(crate) fn cancel(&self, key: &FlowCreditKey) -> bool {
        let mut st = self.shared.lock();
        if st.pending.remove(key).is_some() {
            st.order.retain(|k| k != key);
            true
        } else {
            false
        }
    }

    pub(crate) fn cancel_host(&self, scope_id: u64, host_id: &HostId) -> usize {
        let mut st = self.shared.lock();
        let before = st.pending.len();
        st.pending
            .retain(|k, _| !(k.scope_id == scope_id && &k.host_id == host_id));
        st.order
            .retain(|k| !(k.scope_id == scope_id && &k.host_id == host_id));
        before.saturating_sub(st.pending.len())
    }

    /// 幂等停机：清空待发队列、唤醒并等待工作线程退出（在工作线程自身内调用则不自 join）。
    pub(crate) fn shutdown(&self) {
        let me = thread::current().id();
        let handle = {
            let mut st = self.shared.lock();
            st.stopped = true;
            st.order.clear();
            st.pending.clear();
            self.shared.cv.notify_all();
            if st.worker_tid == Some(me) {
                return;
            }
            st.worker.take()
        };
        if let Some(h) = handle {
            let _ = h.join();
        }
        let mut st = self.shared.lock();
        if st.worker_running && st.worker_tid != Some(me) {
            #[cfg(test)]
            {
                st.shutdown_waiters += 1;
            }
            while st.worker_running && st.worker_tid != Some(me) {
                st = self.shared.cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            #[cfg(test)]
            {
                st.shutdown_waiters -= 1;
            }
        }
    }

    #[cfg(test)]
    pub(super) fn has_worker(&self) -> bool {
        self.shared.lock().worker.is_some()
    }

    #[cfg(test)]
    pub(super) fn shutdown_waiters(&self) -> usize {
        self.shared.lock().shutdown_waiters
    }
}

impl Drop for FlowCreditQueue {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn worker_loop(shared: Arc<QueueShared>, dispatch: DispatchFn) {
    let _running = RunningGuard(&shared);
    loop {
        let next = {
            let mut st = shared.lock();
            while !st.stopped && st.order.is_empty() {
                st = shared.cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            if st.stopped {
                break;
            }
            let Some(key) = st.order.pop_front() else {
                continue;
            };
            let Some(entry) = st.pending.get_mut(&key) else {
                continue;
            };
            let chunk_frames = entry.frames.min(u64::from(u32::MAX)) as u32;
            let chunk_bytes = entry.bytes;
            entry.frames -= u64::from(chunk_frames);
            entry.bytes = 0;
            if entry.frames == 0 && entry.bytes == 0 {
                st.pending.remove(&key);
            } else {
                st.order.push_back(key.clone());
            }
            (key, chunk_frames, chunk_bytes)
        };
        (dispatch)(&next.0, next.1, next.2);
    }
}

#[cfg(unix)]
mod unix_sender {
    use super::{FlowCreditKey, FlowCreditQueue, DEFAULT_MAX_PENDING_KEYS};
    use crate::pty_host_client::{conn::DEFAULT_RPC_TIMEOUT, manager::PtyHostManager};
    use kaya_pty_protocol::{ControlRequest, ControlResponse, HostId, HostSessionId};
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Weak,
    };

    static NEXT_SCOPE_ID: AtomicU64 = AtomicU64::new(1);

    pub(crate) fn send_flow_credit_off_lock(
        manager: &PtyHostManager,
        host_id: &HostId,
        host_session_id: &HostSessionId,
        frames: u32,
        bytes: u64,
    ) -> bool {
        if frames == 0 && bytes == 0 {
            return true;
        }
        let Some(conn) = manager.conn_for_host(host_id) else {
            return false;
        };
        matches!(
            conn.rpc(
                &ControlRequest::FlowCredit {
                    host_session_id: host_session_id.clone(),
                    frames,
                    bytes,
                },
                DEFAULT_RPC_TIMEOUT,
            ),
            Ok((ControlResponse::Ok, None))
        )
    }

    pub(crate) struct HostedFlowCreditSender {
        scope_id: u64,
        queue: FlowCreditQueue,
        #[cfg(test)]
        enqueued_frames: AtomicU64,
        #[cfg(test)]
        enqueued_bytes: AtomicU64,
    }

    impl HostedFlowCreditSender {
        pub(crate) fn new(manager: &Arc<PtyHostManager>) -> Self {
            Self::with_capacity(manager, DEFAULT_MAX_PENDING_KEYS)
        }

        pub(crate) fn with_capacity(
            manager: &Arc<PtyHostManager>,
            max_pending_keys: usize,
        ) -> Self {
            let scope_id = NEXT_SCOPE_ID.fetch_add(1, Ordering::Relaxed);
            let weak: Weak<PtyHostManager> = Arc::downgrade(manager);
            let queue = FlowCreditQueue::new(max_pending_keys, move |key, frames, bytes| {
                if let Some(mgr) = weak.upgrade() {
                    let _ = send_flow_credit_off_lock(
                        &mgr,
                        &key.host_id,
                        &key.host_session_id,
                        frames,
                        bytes,
                    );
                }
            });
            Self {
                scope_id,
                queue,
                #[cfg(test)]
                enqueued_frames: AtomicU64::new(0),
                #[cfg(test)]
                enqueued_bytes: AtomicU64::new(0),
            }
        }

        pub(crate) fn scope_id(&self) -> u64 {
            self.scope_id
        }

        pub(crate) fn enqueue(
            &self,
            host_id: HostId,
            host_session_id: HostSessionId,
            frames: u32,
            bytes: u64,
        ) -> bool {
            let ok = self.queue.enqueue(
                FlowCreditKey {
                    scope_id: self.scope_id,
                    host_id,
                    host_session_id,
                },
                frames,
                bytes,
            );
            #[cfg(test)]
            if ok {
                self.enqueued_frames
                    .fetch_add(u64::from(frames), Ordering::SeqCst);
                self.enqueued_bytes.fetch_add(bytes, Ordering::SeqCst);
            }
            ok
        }

        #[cfg(test)]
        pub(crate) fn test_enqueued_totals(&self) -> (u64, u64) {
            (
                self.enqueued_frames.load(Ordering::SeqCst),
                self.enqueued_bytes.load(Ordering::SeqCst),
            )
        }

        pub(crate) fn cancel(&self, host_id: &HostId, host_session_id: &HostSessionId) -> bool {
            self.queue.cancel(&FlowCreditKey {
                scope_id: self.scope_id,
                host_id: host_id.clone(),
                host_session_id: host_session_id.clone(),
            })
        }

        pub(crate) fn cancel_host(&self, host_id: &HostId) -> usize {
            self.queue.cancel_host(self.scope_id, host_id)
        }

        pub(crate) fn shutdown(&self) {
            self.queue.shutdown();
        }
    }
}

#[cfg(unix)]
pub(crate) use unix_sender::{send_flow_credit_off_lock, HostedFlowCreditSender};

#[cfg(test)]
#[path = "hosted_credit_test.rs"]
mod tests;
