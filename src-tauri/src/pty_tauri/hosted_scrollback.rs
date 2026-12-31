#![allow(dead_code)]
//! L5b2 契约底座：托管 PTY 锁外滚动日志 RPC 桥（严禁在 `SCROLLBACK_APPEND_LOCK` / `PtyState::sessions` 内执行 RPC）。

pub(crate) fn trim_leading_utf8_continuations(bytes: &[u8]) -> &[u8] {
    let mut skip = 0;
    while skip < bytes.len() && skip < 3 && (bytes[skip] & 0b1100_0000) == 0b1000_0000 {
        skip += 1;
    }
    &bytes[skip..]
}

#[cfg(unix)]
mod unix_bridge {
    use super::trim_leading_utf8_continuations;
    use crate::pty_host_client::{conn::*, manager::PtyHostManager};
    use kaya_pty_protocol::*;
    use parking_lot::Mutex;
    use std::{
        collections::{HashMap, HashSet, VecDeque},
        path::{Path, PathBuf},
        sync::{Arc, Condvar, LazyLock},
        time::Duration,
    };
    const ERR_STALE: &str = "hosted_scrollback_stale_owner";
    const ERR_FENCED: &str = "hosted_scrollback_delete_fenced";
    const ERR_UNAVAIL: &str = "hosted_scrollback_delete_host_unavailable";
    const MAX_RETIRED_OWNERS: usize = 4096;

    pub(crate) fn normalize_scrollback_path(path: &Path) -> PathBuf {
        match (path.parent(), path.file_name()) {
            (Some(p), Some(n)) if !p.as_os_str().is_empty() => {
                crate::pty_host_client::manager::canonicalize_ancestor(p).join(n)
            }
            _ => path.to_path_buf(),
        }
    }

    #[derive(Clone)]
    pub(crate) struct HostedScrollbackHandle {
        pub path: PathBuf,
        pub owner_id: String,
        pub pane_id: PaneId,
        pub host_id: HostId,
        pub host_session_id: HostSessionId,
        pub manager: Arc<PtyHostManager>,
    }
    impl HostedScrollbackHandle {
        fn same_gen(&self, o: &Self) -> bool {
            (
                &self.owner_id,
                &self.pane_id,
                &self.host_id,
                &self.host_session_id,
            ) == (&o.owner_id, &o.pane_id, &o.host_id, &o.host_session_id)
                && Arc::ptr_eq(&self.manager, &o.manager)
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) enum HostedDeleteOutcome {
        NotHosted,
        Deleted,
        Failed(String),
    }
    pub(crate) enum HostedGateDeleteStep {
        HostDeleted(HostedScrollbackPathGuard),
        LocalUnlink(HostedScrollbackPathGuard),
        Failed(String),
    }
    pub(super) type GateInner = (
        HashSet<PathBuf>,
        HashMap<PathBuf, HostId>,
        usize,
        HashSet<(PathBuf, HostId)>,
        HashSet<PathBuf>,
    );
    static ACTIVE: LazyLock<Mutex<HashMap<PathBuf, HostedScrollbackHandle>>> =
        LazyLock::new(Default::default);
    static RETIRED_OWNERS: LazyLock<Mutex<(VecDeque<String>, HashSet<String>)>> =
        LazyLock::new(Default::default);
    pub(super) static PATH_LIFECYCLE_GATE: LazyLock<(std::sync::Mutex<GateInner>, Condvar)> =
        LazyLock::new(Default::default);

    fn gate_lock() -> std::sync::MutexGuard<'static, GateInner> {
        PATH_LIFECYCLE_GATE
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }
    pub(crate) struct HostedScrollbackPathGuard(PathBuf);
    impl Drop for HostedScrollbackPathGuard {
        fn drop(&mut self) {
            let mut g = gate_lock();
            g.0.remove(&self.0);
            g.4.remove(&self.0);
            g.3.retain(|(p, _)| p != &self.0);
            PATH_LIFECYCLE_GATE.1.notify_all();
        }
    }
    fn acquire_gate_norm(
        key: PathBuf,
        reject_fenced: bool,
        mark_deleting: bool,
    ) -> Result<HostedScrollbackPathGuard, String> {
        let mut g = gate_lock();
        while g.0.contains(&key) {
            g.2 += 1;
            PATH_LIFECYCLE_GATE.1.notify_all();
            g = PATH_LIFECYCLE_GATE
                .1
                .wait(g)
                .unwrap_or_else(|e| e.into_inner());
            g.2 -= 1;
        }
        if reject_fenced && g.1.contains_key(&key) {
            return Err(ERR_FENCED.into());
        }
        g.0.insert(key.clone());
        if mark_deleting {
            g.4.insert(key.clone());
        }
        Ok(HostedScrollbackPathGuard(key))
    }
    pub(crate) fn try_lock_hosted_scrollback_path(
        p: &Path,
    ) -> Result<HostedScrollbackPathGuard, String> {
        acquire_gate_norm(normalize_scrollback_path(p), true, false)
    }
    pub(crate) fn is_delete_inflight_or_fenced_norm(norm: &Path) -> bool {
        let g = gate_lock();
        g.4.contains(norm) || g.1.contains_key(norm)
    }
    #[cfg(test)]
    pub(crate) fn path_gate_waiters() -> usize {
        gate_lock().2
    }
    pub(crate) fn clear_hosted_scrollback_delete_fence(path: &Path, dead_host_id: &HostId) {
        let norm = normalize_scrollback_path(path);
        let mut g = gate_lock();
        if g.1.get(&norm) == Some(dead_host_id) {
            g.1.remove(&norm);
        }
        if g.0.contains(&norm) {
            g.3.insert((norm, dead_host_id.clone()));
        }
    }
    pub(crate) fn fenced_host_ids_under(dir: &Path) -> Vec<HostId> {
        let dir = crate::pty_host_client::manager::canonicalize_ancestor(dir);
        let g = gate_lock();
        let set: HashSet<HostId> =
            g.1.iter()
                .filter(|(p, _)| p.starts_with(&dir))
                .map(|(_, h)| h.clone())
                .collect();
        set.into_iter().collect()
    }
    pub(crate) fn clear_hosted_scrollback_delete_fences_for_host_under(
        dir: &Path,
        dead_host_id: &HostId,
    ) {
        let dir = crate::pty_host_client::manager::canonicalize_ancestor(dir);
        let mut g = gate_lock();
        g.1.retain(|p, h| !(p.starts_with(&dir) && h == dead_host_id));
        let inflight: Vec<_> =
            g.0.iter()
                .filter(|p| p.starts_with(&dir))
                .cloned()
                .collect();
        for p in inflight {
            g.3.insert((p, dead_host_id.clone()));
        }
    }
    pub(crate) fn register_hosted_scrollback(
        path: PathBuf,
        owner_id: String,
        pane_id: PaneId,
        host_id: HostId,
        host_session_id: HostSessionId,
        manager: Arc<PtyHostManager>,
    ) {
        let path = normalize_scrollback_path(&path);
        let h = HostedScrollbackHandle {
            path: path.clone(),
            owner_id: owner_id.clone(),
            pane_id,
            host_id,
            host_session_id,
            manager,
        };
        ACTIVE.lock().insert(path, h);
        RETIRED_OWNERS.lock().1.remove(&owner_id);
    }
    pub(crate) fn retire_hosted_scrollback(path: &Path, owner_id: &str) {
        let norm = normalize_scrollback_path(path);
        {
            let mut r = RETIRED_OWNERS.lock();
            if r.1.insert(owner_id.to_owned()) {
                r.0.push_back(owner_id.to_owned());
                if r.0.len() > MAX_RETIRED_OWNERS {
                    if let Some(old) = r.0.pop_front() {
                        r.1.remove(&old);
                    }
                }
            }
        }
        {
            let mut m = ACTIVE.lock();
            if m.get(&norm).is_some_and(|e| e.owner_id == owner_id) {
                m.remove(&norm);
            }
        }
        super::super::GENERATION_SCROLLBACK_BASELINES
            .lock()
            .retain(|_, e| e.owner_id.as_deref() != Some(owner_id));
    }
    pub(crate) fn lookup_hosted_scrollback_norm(
        norm: &Path,
        expected_owner: Option<&str>,
    ) -> Option<HostedScrollbackHandle> {
        let e = ACTIVE.lock().get(norm)?.clone();
        expected_owner
            .map_or(true, |o| e.owner_id == o)
            .then_some(e)
    }
    pub(crate) fn lookup_hosted_scrollback(
        path: &Path,
        expected_owner: Option<&str>,
    ) -> Option<HostedScrollbackHandle> {
        lookup_hosted_scrollback_norm(&normalize_scrollback_path(path), expected_owner)
    }
    pub(crate) fn is_retired_hosted_owner(owner_id: &str) -> bool {
        RETIRED_OWNERS.lock().1.contains(owner_id)
    }
    fn is_reg(h: &HostedScrollbackHandle) -> bool {
        ACTIVE.lock().get(&h.path).is_some_and(|e| e.same_gen(h))
    }
    fn resolve_conn(h: &HostedScrollbackHandle) -> Option<Arc<HostConn>> {
        if !is_reg(h) {
            return None;
        }
        let (c, hs) = h.manager.conn_for_pane(&h.pane_id)?;
        (c.host_id == h.host_id && hs == h.host_session_id).then_some(c)
    }
    fn fence_req(h: &HostedScrollbackHandle) -> ControlRequest {
        ControlRequest::QueryScrollbackFence {
            host_session_id: h.host_session_id.clone(),
        }
    }
    pub(crate) fn query_hosted_fence_off_lock(
        h: &HostedScrollbackHandle,
    ) -> Option<ScrollbackFenceInfo> {
        let conn = resolve_conn(h)?;
        let (resp, _) = conn.rpc(&fence_req(h), DEFAULT_RPC_TIMEOUT).ok()?;
        resolve_conn(h)?;
        match resp {
            ControlResponse::ScrollbackFenceAck { fence } => Some(fence),
            _ => None,
        }
    }
    pub(crate) fn read_hosted_range_off_lock(
        h: &HostedScrollbackHandle,
        baseline_monotonic_offset: u64,
        max_raw_bytes: usize,
    ) -> Result<(String, bool), String> {
        let conn = resolve_conn(h).ok_or_else(|| ERR_STALE.to_owned())?;
        if max_raw_bytes == 0 {
            return Ok((String::new(), false));
        }
        let req = ControlRequest::ReadScrollbackRange {
            pane_id: h.pane_id.clone(),
            baseline_monotonic_offset,
            max_bytes: max_raw_bytes,
        };
        let (resp, _) = conn
            .rpc(&req, DEFAULT_RPC_TIMEOUT)
            .map_err(|e| format!("read_hosted_scrollback_range:{e:?}"))?;
        let alive = matches!(
            conn.rpc(&fence_req(h), DEFAULT_RPC_TIMEOUT),
            Ok((ControlResponse::ScrollbackFenceAck { .. }, _))
        );
        if !alive || resolve_conn(h).is_none() {
            return Err(ERR_STALE.into());
        }
        match resp {
            ControlResponse::ScrollbackRangeAck { chunk } => {
                let t = chunk.truncated_before_baseline;
                let s = if t {
                    trim_leading_utf8_continuations(&chunk.data)
                } else {
                    &chunk.data
                };
                Ok((String::from_utf8_lossy(s).into_owned(), t))
            }
            ControlResponse::Error { code, .. } => {
                Err(format!("read_hosted_scrollback_range:{code:?}"))
            }
            _ => Err("read_hosted_scrollback_range:unexpected_response".into()),
        }
    }
    fn send_delete_rpc_under_gate(
        h: &HostedScrollbackHandle,
        timeout: Duration,
        hook: Option<&dyn Fn()>,
    ) -> Result<(), (Option<HostErrorCode>, String)> {
        let conn = match h.manager.conn_for_pane(&h.pane_id) {
            Some((c, hs)) if c.host_id == h.host_id && hs == h.host_session_id => c,
            Some(_) => return Err((None, ERR_STALE.into())),
            None => match h.manager.conn_for_host(&h.host_id) {
                Some(c) => c,
                None => return Err((None, ERR_UNAVAIL.into())),
            },
        };
        if let Some(f) = hook {
            f();
        }
        let req = ControlRequest::DeleteScrollback {
            pane_id: h.pane_id.clone(),
        };
        match conn.rpc(&req, timeout) {
            Ok((ControlResponse::Ok, _)) => Ok(()),
            Ok((ControlResponse::Error { code, .. }, _)) => Err((
                Some(code),
                format!("hosted_scrollback_delete_rejected:{code:?}"),
            )),
            Ok(_) => Err((None, "hosted_scrollback_delete_unexpected".into())),
            Err(code) => {
                let mut g = gate_lock();
                if !g.3.contains(&(h.path.clone(), h.host_id.clone())) {
                    g.1.insert(h.path.clone(), h.host_id.clone());
                }
                Err((None, format!("hosted_scrollback_delete_rpc:{code:?}")))
            }
        }
    }
    pub(super) fn delete_handle_impl(
        h: &HostedScrollbackHandle,
        timeout: Duration,
        hook: Option<&dyn Fn()>,
    ) -> HostedDeleteOutcome {
        let Ok(_gate) = acquire_gate_norm(h.path.clone(), false, true) else {
            return HostedDeleteOutcome::Failed("hosted_scrollback_gate_error".into());
        };
        if !is_reg(h) {
            return HostedDeleteOutcome::Failed(ERR_STALE.into());
        }
        match send_delete_rpc_under_gate(h, timeout, hook) {
            Ok(()) => HostedDeleteOutcome::Deleted,
            Err((_, e)) => HostedDeleteOutcome::Failed(e),
        }
    }
    pub(crate) fn delete_scrollback_under_gate(
        path: &Path,
        hook: Option<&dyn Fn()>,
    ) -> HostedGateDeleteStep {
        let norm = normalize_scrollback_path(path);
        let pre = ACTIVE.lock().get(&norm).cloned();
        let gate = match acquire_gate_norm(norm.clone(), pre.is_none(), true) {
            Ok(g) => g,
            Err(e) => return HostedGateDeleteStep::Failed(e),
        };
        let Some(h) = ACTIVE.lock().get(&norm).cloned() else {
            return if gate_lock().1.contains_key(&norm) {
                HostedGateDeleteStep::Failed(ERR_FENCED.into())
            } else {
                HostedGateDeleteStep::LocalUnlink(gate)
            };
        };
        if pre.as_ref().is_none_or(|p| !h.same_gen(p)) {
            return HostedGateDeleteStep::Failed(ERR_STALE.into());
        }
        match send_delete_rpc_under_gate(&h, Duration::from_secs(2), hook) {
            Ok(()) => {
                retire_hosted_scrollback(&norm, &h.owner_id);
                HostedGateDeleteStep::HostDeleted(gate)
            }
            Err((Some(HostErrorCode::SessionClosed), _))
                if ACTIVE.lock().get(&norm).is_none_or(|x| x.same_gen(&h)) =>
            {
                retire_hosted_scrollback(&norm, &h.owner_id);
                HostedGateDeleteStep::LocalUnlink(gate)
            }
            Err((Some(HostErrorCode::SessionClosed), _)) => {
                HostedGateDeleteStep::Failed(ERR_STALE.into())
            }
            Err((_, e)) => HostedGateDeleteStep::Failed(e),
        }
    }
    #[cfg(test)]
    pub(crate) fn delete_hosted_scrollback_with_hook(
        path: &Path,
        hook: &dyn Fn(),
    ) -> HostedDeleteOutcome {
        let Some(expected) = lookup_hosted_scrollback(path, None) else {
            return HostedDeleteOutcome::NotHosted;
        };
        delete_handle_impl(&expected, Duration::from_secs(2), Some(hook))
    }
    #[cfg(test)]
    pub(crate) fn inflight_fence_tombstone_count() -> usize {
        gate_lock().3.len()
    }
    pub(crate) fn delete_hosted_scrollback_off_lock(path: &Path) -> HostedDeleteOutcome {
        let Some(expected) = lookup_hosted_scrollback(path, None) else {
            return HostedDeleteOutcome::NotHosted;
        };
        delete_handle_impl(&expected, Duration::from_secs(2), None)
    }
    pub(crate) fn delete_hosted_scrollback_handle_off_lock(
        h: &HostedScrollbackHandle,
    ) -> HostedDeleteOutcome {
        delete_handle_impl(h, Duration::from_secs(2), None)
    }
}
#[cfg(unix)]
#[allow(unused_imports)]
pub(crate) use unix_bridge::*;
#[cfg(all(test, unix))]
#[path = "hosted_scrollback_test.rs"]
mod tests;
